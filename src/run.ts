// Envoi des messages et boucle d'agent : streaming, outils, approbations, contexte et consommation.
import { api, type ApiMessage, type Conversation, type ImageRequest, type Message, type ModelInfo, type ToolCallRec, type Usage } from "./api";
import { COMPACT_PROMPT, DELEGATE_TOOL, MAX_SUBAGENTS, SUBAGENT_PROMPT, delegateToolDef, looksUnfinished, toApiMessages, toolLabel } from "./agent";
import { addUsage, contextTokens, conversationUsage, fmtCost, fmtDuration, fmtTokens, today, usageOf } from "./usage";
import { escapeHtml } from "./markdown";
import { workspaceLabel } from "./ssh-ui";
import { scheduleGitRefresh } from "./git-ui";
import { findProject } from "./projects-ui";
import { activeRuns, el, errMsg, maxContext, modelInfo, newRun, opts, projectKey, runFor, runOfTask, runsOf, shown, state, sysPrompt, toolCtx, uid, type Activity, type RunOutcome, type RunState } from "./state";
import { autoGrow, autoModel, modelsOf, modelTitle, toast } from "./ui";
import { refreshConvs, renderSidebar } from "./sidebar";
import { loadInstructions, renderChrome, toggleWsMenu, updateComposerState } from "./chrome";
import { guessRisk, renderConversation, rerenderMessage, rerenderSubagent, scrollBottom } from "./thread";
import { renderAttachments } from "./attachments";
import { openSettings } from "./settings-ui";
import { checkBudget } from "./budget";
import { locale, onLangChange, t } from "./i18n";
import { NOTE_TOOL, bulletinClose, bulletinDigest, bulletinNote, bulletinOpen, bulletinTool, noteText, noteToolDef } from "./bulletin";

const MAX_CHAT_STEPS = 15;
const MAX_AUTO_CONTINUE = 2;
const AUTO_CONTINUE_TEXT = () => t("autoContinueText");

// ---------------------------------------------------------------- envoi et boucle d'agent

/** Conversations supprimées : une exécution qui s'arrête ne doit pas les recréer. */
const deleted = new Set<string>();
export const markDeleted = (id: string) => deleted.add(id);

/** Enregistre une conversation (affichée ou non : une exécution peut tourner en arrière-plan). */
export async function saveConv(conv: Conversation) {
  if (deleted.has(conv.id)) return;
  conv.updatedAt = Date.now();
  try {
    await api.saveConversation(conv);
    await refreshConvs();
  } catch (e) {
    toast(`${t("savingFailed")} ${errMsg(e)}`, true);
  }
}

export async function saveCurrent() {
  if (state.current) await saveConv(state.current);
}

/** Envoie le message du composeur. `continueTask` : relance cette tâche (bouton « Continuer »). */
export async function send(continueTask?: string) {
  const text = el.input.value.trim();
  const { images, files } = state.pending;
  // Composeur vide pendant une exécution : le bouton sert à l'arrêter (tâche sélectionnée).
  if (!text && !images.length && !files.length) return state.busy ? stop() : undefined;
  if (!state.keyConfigured) return openSettings();

  const o = opts();
  if (o.kind === "code" && !o.workspace) {
    toast(t("chooseWorkdirFirst"), true);
    return toggleWsMenu(true);
  }
  const model = state.selectedModel;
  const media = state.mediaMode;
  // Vidéo : une image jointe sert d'image de départ ; sinon, pas de pièces jointes en création.
  const allowed = media === "video" ? images.length <= 1 && !files.length : !images.length && !files.length;
  if (media && !allowed) {
    toast(
      media === "video"
        ? t("videoAttachMax")
        : t("mediaNoAttachments"),
      true,
    );
    return;
  }
  if (!media && modelInfo(model)?.e2ee && (images.length || o.kind === "code")) {
    toast(
      o.kind === "code"
        ? t("e2eeNoTools")
        : t("e2eeTextOnly"),
      true,
    );
    return;
  }
  if (!media && images.length && modelInfo(model)?.vision === false) {
    toast(`${t("modelNoVision")} ${model} ${t("modelNoVisionSuffix")}`, true);
    return;
  }

  if (!state.current) {
    const now = Date.now();
    const title = (text || files[0]?.name || "Image").replace(/\s+/g, " ").slice(0, 60);
    state.current = {
      id: uid(),
      title,
      kind: o.kind,
      model,
      createdAt: now,
      updatedAt: now,
      systemPrompt: state.settings.systemPrompts.find((p) => p.id === o.promptId)?.text ?? null,
      promptId: o.promptId ?? "",
      ...(o.reasoningEffort ? { reasoningEffort: o.reasoningEffort } : {}),
      ...(o.kind === "chat" && o.compareModel ? { compareModel: o.compareModel } : {}),
      ...(o.character ? { character: o.character } : {}),
      messages: [],
      workspace: o.workspace,
      permissionMode: o.permissionMode,
      webSearch: o.webSearch,
      mcp: o.mcp,
      ...(o.kind === "code" && o.systemAccess ? { systemAccess: true } : {}),
      ...(o.kind === "chat" && o.media ? { media: o.media } : {}),
      ...(o.projectId ? { projectId: o.projectId } : {}),
    };
  }
  // Conversation déjà en cours d'exécution : la question démarre une tâche parallèle.
  const busyConv = runsOf(state.current.id).some((r) => !r.internal);
  const resumed = typeof continueTask === "string" && state.current.tasks?.some((x) => x.id === continueTask) ? continueTask : undefined;
  const taskId = busyConv ? startTask(state.current, text || files[0]?.name || "") : resumed;
  state.current.messages.push({
    id: uid(),
    role: "user",
    content: text,
    createdAt: Date.now(),
    ...(images.length ? { images: [...images] } : {}),
    ...(files.length ? { files: [...files] } : {}),
    // Image de départ d'une vidéo : jamais envoyée au modèle de texte.
    ...(media && images.length ? { imageOp: true } : {}),
    ...(taskId ? { taskId } : {}),
  });
  el.input.value = "";
  autoGrow(el.input);
  state.pending = { images: [], files: [] };
  renderAttachments();
  await runTurn();
}

/** Réponse au dernier message : texte (agent) ou image selon le mode de la conversation. */
export const runTurn = () => {
  switch (state.mediaMode) {
    case "image":
      return runImage();
    case "video":
    case "music":
      return runQueued(state.mediaMode);
    default:
      return runAgent();
  }
};


// ---------------------------------------------------------------- activité, contexte, consommation

// ---------------------------------------------------------------- tâches dans une conversation

/** Crée une tâche (sous-ensemble du fil) et renvoie son identifiant. */
function startTask(conv: Conversation, text: string): string {
  const now = Date.now();
  const id = uid();
  (conv.tasks ??= []).push({
    id,
    title: text.replace(/\s+/g, " ").trim().slice(0, 60) || t("taskUntitled"),
    status: "running",
    createdAt: now,
    updatedAt: now,
    fromIndex: conv.messages.length,
  });
  return id;
}

/** Statut enregistré d'une tâche (sans effet pour le fil principal). */
function setTaskStatus(conv: Conversation, run: RunState, status: NonNullable<Conversation["tasks"]>[number]["status"]) {
  const task = run.taskId ? conv.tasks?.find((x) => x.id === run.taskId) : undefined;
  if (task) Object.assign(task, { status, updatedAt: Date.now() });
}

/**
 * Prépare une exécution : son message de départ (le dernier du fil), sa tâche, et le contexte
 * qu'elle verra — tout le fil, sauf le travail en cours des autres exécutions.
 */
function startRun(conv: Conversation): RunState {
  const trigger = conv.messages[conv.messages.length - 1];
  const others = runsOf(conv.id);
  const run = newRun(conv.id, trigger?.taskId);
  if (trigger) run.own.add(trigger.id);
  for (const m of conv.messages) if (!others.some((r) => r.own.has(m.id))) run.context.add(m.id);
  setTaskStatus(conv, run, "running");
  // La nouvelle tâche devient la tâche suivie (barre d'activité, Échap).
  state.selectedRun.set(conv.id, run.id);
  return run;
}

/**
 * Ajoute un message produit par une exécution juste après son dernier message : chaque tâche
 * reste un bloc contigu du fil, ce qui garde un historique valide pour l'API (appels d'outils
 * suivis de leurs résultats) même quand plusieurs tâches écrivent en même temps.
 */
function place(conv: Conversation, run: RunState, msg: Message) {
  // Sous-agent : son déroulé vit dans l'appel `delegate`, hors du fil.
  if (run.sub) {
    run.sub.rec.messages.push(msg);
    run.own.add(msg.id);
    return;
  }
  if (run.taskId) msg.taskId = run.taskId;
  let i = conv.messages.length - 1;
  while (i >= 0 && !run.own.has(conv.messages[i].id)) i--;
  conv.messages.splice(i < 0 ? conv.messages.length : i + 1, 0, msg);
  run.own.add(msg.id);
}

/** Dernier message produit par une exécution. */
function lastOwn(conv: Conversation, run: RunState): Message | undefined {
  if (run.sub) return run.sub.rec.messages[run.sub.rec.messages.length - 1];
  for (let i = conv.messages.length - 1; i >= 0; i--) if (run.own.has(conv.messages[i].id)) return conv.messages[i];
  return undefined;
}

/** Fil vu par une exécution : son contexte de départ et ses propres messages (compaction recalée). */
function apiView(conv: Conversation, run: RunState, exclude?: Message): Conversation {
  // Sous-agent : sa consigne et ses tours seulement (il ne voit pas la conversation).
  if (run.sub) return { ...conv, messages: run.sub.rec.messages.filter((m) => m !== exclude), compaction: undefined, tasks: undefined };
  const keep = (m: Message) => m !== exclude && (run.context.has(m.id) || run.own.has(m.id));
  const messages = conv.messages.filter(keep);
  const compaction = conv.compaction && { ...conv.compaction, upto: conv.messages.slice(0, conv.compaction.upto).filter(keep).length };
  return { ...conv, messages, compaction };
}

/** Extraits de projet propres à l'exécution (une tâche a sa propre question). */
const pkey = (run: RunState) => projectKey(run.convId, run.taskId);

/**
 * Clé de cache du contexte Venice : stable d'un tour à l'autre pour le fil principal, propre à
 * chaque tâche (préfixes différents).
 */
const cacheKeyOf = (conv: Conversation, run: RunState) => (run.taskId ? `${conv.id}:${run.taskId}` : conv.id);

/** Invite système d'une exécution (consignes du sous-agent en plus pour un sous-agent). */
const sysFor = (conv: Conversation, run: RunState) =>
  run.sub ? `${sysPrompt(conv, pkey(run))}\n\n${SUBAGENT_PROMPT}` : sysPrompt(conv, pkey(run));

/** Redessine un message d'une exécution ; pour un sous-agent, ce message dans sa carte. */
const redraw = (run: RunState, msg: Message, force = false) =>
  run.sub ? rerenderSubagent(run.sub.host, run.sub.rec, msg, force) : rerenderMessage(msg, force);

/** Redessine tout ce qu'affiche une exécution (le fil, ou la carte d'un sous-agent). */
function repaint(conv: Conversation, run: RunState) {
  if (run.sub) rerenderSubagent(run.sub.host, run.sub.rec, undefined, true);
  else if (shown(conv)) renderConversation();
}

/** L'agent principal peut-il déléguer ? Mode Code, hors E2EE (pas d'outils), pas de sous-sous-agent. */
const canDelegate = (conv: Conversation, run: RunState) => conv.kind === "code" && !run.sub && !modelInfo(run.model)?.e2ee;

/** Bulletin partagé : agents du mode Code qui travaillent dans un dossier de projet (hors E2EE). */
const onBulletin = (conv: Conversation, run: RunState) => conv.kind === "code" && !!conv.workspace && !modelInfo(run.model)?.e2ee;

/** Libellé d'une exécution sur le bulletin : la conversation, puis la tâche ou le sous-agent. */
const bulletinTitle = (conv: Conversation, run: RunState) => {
  const own = run.sub ? run.sub.rec.title : run.taskId ? runTitle(run, conv) : "";
  return own ? `${conv.title} › ${own}` : conv.title;
};

/** Libellé d'une exécution : le sous-agent, la tâche, sinon la conversation. */
export function runTitle(run: RunState, conv?: Conversation): string {
  if (run.sub) return run.sub.rec.title;
  const task = run.taskId ? conv?.tasks?.find((x) => x.id === run.taskId) : undefined;
  return task?.title ?? conv?.title ?? "";
}

// ---------------------------------------------------------------- exécutions parallèles

/** Signale un changement d'état des exécutions (panneau des tâches, compteurs). */
export const runsChanged = () => window.dispatchEvent(new Event("venice:runs"));

/** Rafraîchit la barre d'activité chaque seconde tant qu'au moins une exécution est active. */
let activityTimer = 0;
function syncTicker() {
  const any = activeRuns().length > 0;
  if (any && !activityTimer) {
    activityTimer = window.setInterval(() => {
      renderActivity();
      runsChanged();
    }, 1000);
  } else if (!any && activityTimer) {
    clearInterval(activityTimer);
    activityTimer = 0;
  }
}

/** File d'attente : au-delà de `maxParallelRuns` exécutions simultanées, les suivantes patientent. */
const waiting: { run: RunState; go: () => void }[] = [];
let running = 0;
const maxParallel = () => Math.max(1, state.settings.maxParallelRuns || 4);

async function acquireSlot(run: RunState) {
  if (running < maxParallel() && !waiting.length) {
    running++;
    return;
  }
  run.queued = true;
  setActivity(run, t("queuedWaiting"), t("queuedDetail", { n: running, max: maxParallel() }));
  runsChanged();
  await new Promise<void>((go) => waiting.push({ run, go }));
  run.queued = false;
  runsChanged();
}

function releaseSlot() {
  running = Math.max(0, running - 1);
  pumpQueue();
}

/** Démarre les exécutions en attente tant qu'il reste des places (aussi après un changement de réglage). */
export function pumpQueue() {
  while (running < maxParallel() && waiting.length) {
    running++;
    waiting.shift()!.go();
  }
}

/** Début d'une exécution : la conversation reste en mémoire (« vivante ») jusqu'à la fin. */
function beginRun(conv: Conversation) {
  state.live.set(conv.id, conv);
  syncTicker();
  runsChanged();
}

/** Fin d'une exécution : prévient si elle a tourné en arrière-plan. */
function endRun(conv: Conversation, run: RunState) {
  state.runs.delete(run.id);
  if (state.selectedRun.get(conv.id) === run.id) state.selectedRun.delete(conv.id);
  // Sous-agent : son bilan va à l'agent principal (carte, rapport), pas à la barre d'activité.
  if (run.lastRun && !run.sub) state.lastRuns.set(conv.id, run.lastRun);
  // Arrière-plan : autre conversation, ou autre tâche de la conversation affichée.
  if (run.lastRun && !run.sub && (!shown(conv) || run.taskId || runsOf(conv.id).length)) {
    const text = run.lastRun.text();
    toast(t("bgRunDone", { title: runTitle(run, conv), text }), run.lastRun.kind === "error");
  }
  if (shown(conv)) {
    updateComposerState();
    renderActivity();
  }
  syncTicker();
  runsChanged();
}

/** La conversation n'est plus suivie en mémoire une fois toutes ses exécutions terminées. */
function forgetLive(conv: Conversation) {
  if (state.live.get(conv.id) === conv && !runsOf(conv.id).length) state.live.delete(conv.id);
}

function setActivity(run: RunState, phase: string, detail?: string, extra: Partial<Activity> = {}) {
  const a = run.activity;
  if (!a) return;
  if (a.phase !== phase || a.detail !== detail) {
    Object.assign(a, { phase, detail, since: Date.now(), until: undefined }, extra);
  } else {
    Object.assign(a, extra);
  }
  if (state.current?.id === run.convId && runFor(run.convId) === run) renderActivity();
  runsChanged();
}

export function renderActivity() {
  const a = state.activity;
  const done = state.lastRun && state.lastRun.convId === state.current?.id ? state.lastRun : null;
  if (a) {
    const now = Date.now();
    const wait = a.until ? ` ${Math.max(0, Math.ceil((a.until - now) / 1000))} s` : "";
    const step = a.maxSteps > 1 ? ` · ${t("stepShort")} ${a.step}/${a.maxSteps}` : "";
    el.activity.className = "activity busy";
    el.activity.innerHTML = `<span class="pulse"></span><strong>${escapeHtml(a.phase)}${wait}</strong>${
      a.detail ? `<span class="act-detail">${escapeHtml(a.detail)}</span>` : ""
    }<span class="act-meta">${fmtDuration(now - a.since)} · ${t("totalWord")} ${fmtDuration(now - a.runStart)}${step}</span><span class="act-hint">${t("stopHint")}</span>`;
    el.activity.hidden = false;
  } else if (done) {
    const icon = done.kind === "done" ? "✓" : done.kind === "stopped" ? "■" : "⚠";
    el.activity.className = `activity ${done.kind}`;
    el.activity.innerHTML = `<span class="act-icon">${icon}</span><span>${escapeHtml(done.text())}</span>${
      done.canContinue ? `<button type="button" class="btn-primary sm" data-continue>${t("continueWord")}</button>` : ""
    }`;
    el.activity.hidden = false;
  } else {
    el.activity.hidden = true;
  }
}

// Bilan du dernier tour (« Terminé en … ») redessiné dans la nouvelle langue.
onLangChange(renderActivity);

el.activity.addEventListener("click", (e) => {
  if (!(e.target as HTMLElement).closest("[data-continue]") || state.busy) return;
  el.input.value = t("continueDot");
  send(state.lastRun?.taskId);
});



export function renderUsage() {
  const c = state.current;
  if (!c || !c.messages.length || state.mediaMode) {
    el.ctxMeter.hidden = true;
    el.usageInfo.hidden = true;
    return;
  }
  const model = state.busy ? c.model : state.selectedModel || c.model;
  const ctx = contextTokens(c, () => toApiMessages(c, sysPrompt(c)));
  const max = maxContext(model);
  const pct = max ? Math.min(100, Math.round((ctx.tokens / max) * 100)) : null;
  el.ctxMeter.hidden = false;
  el.ctxMeter.classList.toggle("warn", (pct ?? 0) >= 70);
  el.ctxMeter.classList.toggle("crit", (pct ?? 0) >= 90);
  el.ctxMeter.innerHTML = `<span class="bar"><i style="width:${pct ?? 0}%"></i></span>${
    pct !== null ? `${pct} %` : `${ctx.exact ? "" : "≈"}${fmtTokens(ctx.tokens)}`
  }`;
  el.ctxMeter.title =
    `${t("context")} ${ctx.exact ? "" : "≈ "}${fmtTokens(ctx.tokens)} tokens` +
    (max ? ` ${t("contextOver")} ${fmtTokens(max)} (${pct} %), ${t("contextRemaining")} ${fmtTokens(Math.max(0, max - ctx.tokens))}` : ` ${t("contextUnknownMax")}`) +
    (c.compaction ? `\n${t("compactedHistoryAt")} ${new Date(c.compaction.at).toLocaleString(locale())}` : "") +
    (state.settings.autoCompactPercent ? `\n${t("autoCompactAt")} ${state.settings.autoCompactPercent} %` : "") +
    `\n${t("clickToCompact")}`;
  const u = conversationUsage(c, state.settings);
  el.usageInfo.hidden = u.promptTokens + u.completionTokens === 0;
  el.usageInfo.textContent = `${fmtTokens(u.promptTokens + u.completionTokens)} tokens · ${u.cost === null ? t("costQuestion") : fmtCost(u.cost)}`;
  const n = (x: number) => x.toLocaleString(locale());
  el.usageInfo.title =
    `${t("usageTitle")}\n` +
    `${t("inputTokens")} ${n(u.promptTokens)} tokens` +
    (u.cachedTokens ? `, ${t("readFromCache", { n: n(u.cachedTokens) })}` : "") +
    (u.cacheWriteTokens ? `, ${t("cachedWritten", { n: n(u.cacheWriteTokens) })}` : "") +
    `\n${t("outputTokens")} ${n(u.completionTokens)} tokens\n` +
    `${t("estimatedCost")} ${fmtCost(u.cost)} ${t("costNote")}`;
}

el.ctxMeter.addEventListener("click", async () => {
  const c = state.current;
  if (!c || runsOf(c.id).length || !c.messages.length) return;
  const run = newRun(c.id);
  run.internal = true;
  run.model = c.model;
  run.busy = { requestId: "", msgId: "", stopped: false };
  run.activity = { phase: "", since: Date.now(), runStart: Date.now(), step: 0, maxSteps: 0 };
  updateComposerState();
  try {
    await compact(c, run);
    toast(t("historyCompacted"));
  } catch (e) {
    toast(`${t("compactFailed")} ${errMsg(e)}`, true);
  } finally {
    run.busy = null;
    run.activity = null;
    state.runs.delete(run.id);
    updateComposerState();
    renderConversation();
    renderSidebar();
  }
});

function recordUsage(conv: Conversation, model: string, u: Usage, extra: boolean) {
  api.recordUsage(today(), model, u).catch(() => {});
  if (extra) {
    conv.extraUsage ??= {};
    addUsage((conv.extraUsage[model] ??= { promptTokens: 0, completionTokens: 0 }), u);
  }
}

/**
 * Résume l'historique pour libérer le contexte ; les messages restent affichés. Seulement quand
 * l'exécution est seule dans la conversation : le résumé couvre alors tout le fil (tâches
 * terminées comprises), dont les blocs sont complets.
 */
async function compact(conv: Conversation, run: RunState) {
  setActivity(run, t("compactingContext"), t("compactionDetail"));
  const upto = conv.messages.length;
  const messages: ApiMessage[] = toApiMessages(conv, sysFor(conv, run));
  if (messages[messages.length - 1]?.role === "tool") messages.push({ role: "assistant", content: "(Pause.)" });
  messages.push({ role: "user", content: COMPACT_PROMPT() });
  let summary = "";
  let failed = "";
  // Les définitions d'outils accompagnent l'historique (qui contient des appels), mais sans appel possible.
  const tools = await api.toolDefinitions(toolCtx(conv, pkey(run))).catch(() => []);
  const requestId = uid();
  if (run.busy) run.busy.requestId = requestId;
  const model = run.model || conv.model;
  await api.chat(
    requestId,
    { model, messages, temperature: 0.2, maxTokens: 4000, tools: tools.map((t) => t.definition), toolChoice: "none" },
    (ev) => {
      if (ev.type === "delta") summary += ev.text;
      else if (ev.type === "usage") recordUsage(conv, model, usageOf(ev), true);
      else if (ev.type === "retry") setActivity(run, t("compactionRetry"), ev.reason, { until: Date.now() + ev.delaySecs * 1000 });
      else if (ev.type === "done" && ev.cancelled) failed = t("cancelledWord");
    },
  );
  if (failed || !summary.trim()) throw new Error(failed || t("compactedEmpty"));
  conv.compaction = { summary: summary.trim(), upto, at: Date.now() };
  await saveConv(conv);
}

const shouldCompact = (conv: Conversation, run: RunState) => {
  const pctLimit = state.settings.autoCompactPercent;
  const max = maxContext(run.model);
  // Sous-agent : contexte court et propre, jamais compacté (le résumé porterait sur le fil principal).
  if (!pctLimit || !max || conv.messages.length < 4 || run.sub) return false;
  // Plusieurs tâches en cours : pas de compaction (leurs blocs sont inachevés).
  if (runsOf(conv.id).length > 1) return false;
  // Le bloc de l'exécution doit finir le fil : sinon ses prochains messages, insérés avant les
  // blocs suivants, tomberaient dans la partie résumée et l'agent ne verrait plus son travail.
  if (lastOwn(conv, run) !== conv.messages[conv.messages.length - 1]) return false;
  if (conv.compaction && conv.compaction.upto >= conv.messages.length - 1) return false;
  const ctx = contextTokens(conv, () => toApiMessages(conv, sysPrompt(conv)));
  return ctx.tokens >= (max * pctLimit) / 100;
};

// ---------------------------------------------------------------- boucle d'agent

/** Un tour du modèle en streaming. Renvoie false en cas d'erreur ou d'arrêt. */
async function streamTurn(conv: Conversation, run: RunState, msg: Message, tools: Awaited<ReturnType<typeof api.toolDefinitions>>): Promise<boolean> {
  const requestId = uid();
  if (run.busy) Object.assign(run.busy, { requestId, msgId: msg.id });
  const messages = toApiMessages(apiView(conv, run, msg), sysFor(conv, run));
  // Bulletin partagé : ajouté au dernier message de la requête seulement (jamais enregistré), pour
  // garder intact le début de l'historique (cache de contexte) ; il change à chaque étape.
  // Autres conversations : rien pour un modèle non privé (leur contenu ne part pas chez un tiers),
  // sans notes ni bilans en mode « Autonome » (pas d'action déclenchée sans approbation par le
  // texte d'un autre agent).
  const others = modelInfo(run.model)?.privacy !== "private" ? "none" : conv.permissionMode === "auto" ? "files" : "full";
  const digest = onBulletin(conv, run) ? bulletinDigest(run, others) : "";
  const tail = messages[messages.length - 1];
  if (digest && tail && (tail.role === "user" || tail.role === "tool")) messages[messages.length - 1] = { ...tail, content: `${tail.content}\n\n${digest}` };
  // Modèle figé au démarrage : jamais changé en cours de route par une autre tâche (E2EE compris).
  const e2ee = !!modelInfo(run.model)?.e2ee;
  setActivity(run, e2ee ? t("verifyingEnclave") : t("sendingRequest"), run.model);
  let ok = true;
  try {
    await api.chat(
      requestId,
      {
        model: run.model,
        messages,
        temperature: state.settings.temperature,
        maxTokens: state.settings.maxTokens,
        // Chiffrement de bout en bout : l'enclave ne reçoit ni outils ni recherche web.
        tools: e2ee ? [] : tools.map((t) => t.definition),
        webSearch: !e2ee && !!conv.webSearch,
        e2ee,
        reasoningEffort: conv.reasoningEffort || null,
        characterSlug: conv.kind === "chat" ? (conv.character?.slug ?? null) : null,
        cacheKey: cacheKeyOf(conv, run),
      },
      (ev) => {
        switch (ev.type) {
          case "e2ee":
            msg.e2ee = ev.attestation;
            setActivity(run, t("enclaveVerified"), t("e2eeActivity"));
            break;
          case "citations":
            msg.citations = ev.items;
            setActivity(run, t("searchingWeb"), `${ev.items.length} ${ev.items.length > 1 ? t("sourcePlural") : t("sourceSingular")}`);
            break;
          case "delta":
            msg.content += ev.text;
            setActivity(run, t("writing"), `≈ ${fmtTokens(Math.round(msg.content.length / 3.5))} tokens`);
            break;
          case "reasoning":
            msg.reasoning = (msg.reasoning ?? "") + ev.text;
            setActivity(run, t("thinking"), `≈ ${fmtTokens(Math.round(msg.reasoning.length / 3.5))} tokens`);
            break;
          case "usage":
            msg.usage = usageOf(ev);
            // Un sous-agent n'écrit pas dans le fil : sa consommation est comptée à part.
            recordUsage(conv, run.model, msg.usage, !!run.sub);
            break;
          case "toolCalls":
            msg.toolCalls = ev.calls.map((c) => ({ ...c, status: "queued" as const }));
            setActivity(run, t("preparingActions"), `${ev.calls.length} ${ev.calls.length > 1 ? t("toolCallPlural") : t("toolCallSingular")}`);
            break;
          case "retry":
            setActivity(run, t("retryingIn"), `${ev.reason} · ${t("attempt")} ${ev.attempt + 1}/${ev.maxAttempts}`, {
              until: Date.now() + ev.delaySecs * 1000,
            });
            break;
          case "done":
            if (ev.cancelled) {
              msg.cancelled = true;
              ok = false;
            }
            if (ev.finishReason === "length") {
              msg.error = t("truncatedReply");
              ok = false;
            }
            break;
        }
        redraw(run, msg);
        if (ev.type === "usage") renderUsage();
      },
    );
  } catch (e) {
    msg.error = errMsg(e);
    ok = false;
  }
  if (!ok) {
    // Appels d'outils jamais exécutés : on les marque pour garder un historique valide.
    for (const tc of msg.toolCalls ?? []) {
      tc.status = "denied";
      tc.result = t("notExecutedInterrupted");
    }
  }
  return ok && !run.busy?.stopped;
}

/** Réponse d'un second modèle à la même question, affichée à côté de la réponse principale. */
async function streamCompare(conv: Conversation, run: RunState, msg: Message, model: string) {
  const requestId = uid();
  run.busy?.extra?.push(requestId);
  if (run.busy && !run.busy.extra) run.busy.extra = [requestId];
  const cmp: NonNullable<Message["compare"]> = { model, content: "" };
  msg.compare = cmp;
  const messages = toApiMessages(apiView(conv, run, msg), sysPrompt(conv, pkey(run)));
  try {
    await api.chat(
      requestId,
      {
        model,
        messages,
        temperature: state.settings.temperature,
        maxTokens: state.settings.maxTokens,
        tools: [],
        webSearch: !!conv.webSearch && !modelInfo(model)?.e2ee,
        e2ee: !!modelInfo(model)?.e2ee,
        characterSlug: conv.character?.slug ?? null,
        cacheKey: `${cacheKeyOf(conv, run)}:compare`,
      },
      (ev) => {
        if (ev.type === "delta") cmp.content += ev.text;
        else if (ev.type === "reasoning") cmp.reasoning = (cmp.reasoning ?? "") + ev.text;
        else if (ev.type === "usage") {
          cmp.usage = usageOf(ev);
          recordUsage(conv, model, cmp.usage, true);
        } else if (ev.type === "done" && ev.cancelled) cmp.error = t("interrupted");
        rerenderMessage(msg);
      },
    );
  } catch (e) {
    cmp.error = errMsg(e);
  }
  if (!cmp.content && !cmp.error) cmp.error = t("emptyReply");
  rerenderMessage(msg);
}

function waitApproval(run: RunState, tc: ToolCallRec): Promise<"allow" | "always" | "deny"> {
  return new Promise((resolve) => {
    run.approvals.set(tc.id, (d) => {
      run.approvals.delete(tc.id);
      // Marqueur « approbation en attente » de la barre latérale et du panneau des tâches.
      renderSidebar();
      runsChanged();
      resolve(d);
    });
    renderSidebar();
    runsChanged();
  });
}

/** Exécute les appels d'outils d'un message. Renvoie "ok", "denied" ou "stopped". */
async function runToolCalls(conv: Conversation, run: RunState, msg: Message): Promise<"ok" | "denied" | "stopped"> {
  const ctx = toolCtx(conv, pkey(run));
  const calls = msg.toolCalls ?? [];
  let delegation: Promise<boolean> | null = null;
  for (let i = 0; i < calls.length; i++) {
    const tc = calls[i];
    const skipRest = (reason: string) => {
      for (const rest of calls.slice(i)) {
        if (rest.status === "queued" || rest.status === "pending" || rest.status === "running") {
          rest.status = "denied";
          rest.result ??= reason;
        }
      }
      redraw(run, msg, true);
    };
    if (run.busy?.stopped) {
      skipRest(t("notExecutedStopped"));
      return "stopped";
    }

    // Note sur le bulletin partagé : gérée ici (jamais par le backend), sans approbation.
    if (tc.name === NOTE_TOOL) {
      const posted = onBulletin(conv, run) && bulletinNote(run, noteText(tc));
      tc.status = posted ? "done" : "error";
      tc.result = t(posted ? "notePosted" : onBulletin(conv, run) ? "noteEmpty" : "noteUnavailable");
      redraw(run, msg, true);
      continue;
    }

    // Délégation : géré ici (jamais par le backend). Tous les appels `delegate` du message
    // partent ensemble, en parallèle, au premier d'entre eux.
    if (tc.name === DELEGATE_TOOL) {
      if (!canDelegate(conv, run)) {
        tc.status = "error";
        tc.result = t(run.sub ? "delegateUnavailable" : "delegateNotOffered");
        redraw(run, msg, true);
        continue;
      }
      if (!delegation) delegation = runDelegation(conv, run, msg, calls.slice(i).filter((c) => c.name === DELEGATE_TOOL));
      // Action refusée dans un sous-agent : comme un refus ailleurs, tout s'arrête et la main
      // revient à l'utilisateur.
      if (await delegation) {
        skipRest(t("notExecutedDenied"));
        return run.busy?.stopped ? "stopped" : "denied";
      }
      continue;
    }

    // Décision d'approbation prise par le backend, qui la revérifie à l'exécution : un appel
    // risqué n'est exécuté qu'avec le jeton accordé par l'utilisateur pour cet appel précis.
    const mode = conv.permissionMode ?? "ask";
    const policy = await api.toolApproval(ctx, mode, tc.name, tc.arguments).catch(() => null);
    const risk = policy?.risk ?? state.risks.get(tc.name) ?? guessRisk(tc.name);
    // Accès système : un chemin hors du projet demande une approbation renforcée.
    tc.outside = policy?.outside ?? undefined;
    let approval: string | null = null;
    // Décision indisponible : on demande (par prudence).
    if (policy?.required ?? true) {
      if (risk === "write") {
        try {
          tc.diff = (await api.previewTool(ctx, tc.name, tc.arguments)) ?? undefined;
        } catch (e) {
          // Modification impossible (texte introuvable…) : on renvoie l'erreur au modèle sans déranger l'utilisateur.
          tc.status = "error";
          tc.result = t("toolError", { msg: errMsg(e) });
          redraw(run, msg, true);
          continue;
        }
      }
      tc.status = "pending";
      redraw(run, msg, true);
      if (shown(conv)) scrollBottom();
      setActivity(run, t("awaitingYourApproval"), toolLabel(tc));
      notifyAttention(conv);
      const decision = await waitApproval(run, tc);
      if (decision === "deny") {
        tc.status = "denied";
        tc.result = t("userDeniedAction");
        skipRest(t("notExecutedDenied"));
        return run.busy?.stopped ? "stopped" : "denied";
      }
      if (decision === "always") {
        if (risk === "mcp") {
          state.settings.mcpAlwaysAllow = [...new Set([...state.settings.mcpAlwaysAllow, tc.name])];
          // Attendu : le backend relit cette liste pour les appels suivants.
          await api.saveSettings(state.settings).catch((e) => toast(errMsg(e), true));
        } else if (risk === "write" && !tc.outside) {
          conv.permissionMode = "acceptEdits";
          if (shown(conv)) renderChrome();
        }
      }
      approval = await api.approveTool(ctx, tc.name, tc.arguments).catch(() => null);
    }

    tc.status = "running";
    redraw(run, msg, true);
    setActivity(run, t("executing"), toolLabel(tc));
    const requestId = uid();
    if (run.busy) Object.assign(run.busy, { requestId, msgId: msg.id });
    try {
      const out = await api.runTool(requestId, ctx, tc.name, tc.arguments, mode, approval);
      tc.result = out.content;
      tc.status = out.isError ? "error" : "done";
      if (out.diff) tc.diff = out.diff;
    } catch (e) {
      tc.result = t("toolError", { msg: errMsg(e) });
      tc.status = "error";
    }
    bulletinTool(run, tc);
    redraw(run, msg, true);
  }
  await saveConv(conv);
  renderUsage();
  if (conv.kind === "code") scheduleGitRefresh();
  return run.busy?.stopped ? "stopped" : "ok";
}

/** Attire l'attention : fenêtre sans le focus, ou approbation demandée par une tâche en arrière-plan. */
function notifyAttention(conv: Conversation) {
  if (!shown(conv)) toast(t("bgApprovalNeeded", { title: conv.title }));
  if (document.hasFocus()) return;
  document.title = t("approvalRequiredTitle");
  window.addEventListener("focus", () => (document.title = "Venice Desktop"), { once: true });
}

// ---------------------------------------------------------------- délégation (sous-agents)

/** Rapport renvoyé à l'agent principal : au-delà, il est tronqué. */
const MAX_REPORT_CHARS = 30_000;

const argsOf = (tc: ToolCallRec): Record<string, unknown> => {
  try {
    const v = JSON.parse(tc.arguments || "{}");
    return v && typeof v === "object" ? v : {};
  } catch {
    return {};
  }
};

/**
 * Lance en parallèle les sous-agents demandés par un tour de l'agent principal et attend qu'ils
 * aient tous fini. Pendant l'attente, l'agent principal rend sa place dans la file : ses
 * sous-agents peuvent donc toujours démarrer, même avec une seule exécution simultanée.
 * Renvoie vrai si l'utilisateur a refusé une action d'un sous-agent (les autres sont alors arrêtés).
 */
async function runDelegation(conv: Conversation, lead: RunState, host: Message, calls: ToolCallRec[]): Promise<boolean> {
  const subs: ToolCallRec[] = [];
  for (const tc of calls) {
    const a = argsOf(tc);
    const prompt = typeof a.prompt === "string" ? a.prompt.trim() : "";
    const title = (typeof a.description === "string" && a.description.trim()) || prompt;
    if (subs.length >= MAX_SUBAGENTS) {
      tc.status = "error";
      tc.result = t("delegateTooMany", { n: MAX_SUBAGENTS });
    } else if (!prompt) {
      tc.status = "error";
      tc.result = t("delegateMissingPrompt");
    } else {
      const now = Date.now();
      tc.status = "running";
      tc.subagent = {
        id: uid(),
        title: title.replace(/\s+/g, " ").trim().slice(0, 60),
        status: "queued",
        model: lead.model,
        startedAt: now,
        messages: [{ id: uid(), role: "user", content: prompt, createdAt: now }],
      };
      subs.push(tc);
    }
  }
  redraw(lead, host, true);
  if (!subs.length) return false;
  let done = 0;
  let denied = false;
  const progress = () => setActivity(lead, t("subagentsWorking"), t("subagentsProgress", { done, n: subs.length }));
  progress();
  releaseSlot();
  try {
    await Promise.all(
      subs.map(async (tc) => {
        if (await runSubagent(conv, lead, host, tc)) denied = true;
        done++;
        progress();
      }),
    );
  } finally {
    // L'agent principal reprend une place (sans attendre s'il a été arrêté : il va se terminer).
    if (lead.busy?.stopped) running++;
    else await acquireSlot(lead);
  }
  await saveConv(conv);
  return denied;
}

/**
 * Exécute un sous-agent jusqu'à son rapport, puis le renvoie comme résultat de l'appel `delegate`.
 * Renvoie vrai si l'utilisateur a refusé l'une de ses actions.
 */
async function runSubagent(conv: Conversation, lead: RunState, host: Message, tc: ToolCallRec): Promise<boolean> {
  const rec = tc.subagent!;
  const run = newRun(conv.id, rec.id);
  run.sub = { parent: lead, host, rec };
  run.model = lead.model;
  run.own.add(rec.messages[0].id);
  const maxSteps = Math.max(5, state.settings.maxSteps || 100);
  const t0 = Date.now();
  run.busy = { requestId: "", msgId: "", stopped: !!lead.busy?.stopped };
  run.activity = { phase: t("preparing"), since: t0, runStart: t0, step: 1, maxSteps };
  beginRun(conv);
  redraw(run, host, true);
  try {
    await acquireSlot(run);
    try {
      rec.status = "running";
      const started = Date.now();
      Object.assign(run.activity ?? {}, { phase: t("preparing"), detail: undefined, since: started, runStart: started });
      redraw(run, host, true);
      await agentLoop(conv, run, maxSteps, started);
    } finally {
      releaseSlot();
    }
  } catch (e) {
    run.lastRun = { kind: "error", text: () => errMsg(e), canContinue: false, convId: conv.id };
  } finally {
    run.busy = null;
    run.activity = null;
    state.projectCtx.delete(pkey(run));
  }
  // Bilan enregistré avant de retirer l'exécution : la carte passe directement à son statut final.
  const kind = run.lastRun?.kind ?? "error";
  // Rapport : la dernière réponse. Terminé, c'est le dernier tour (vide = pas de rapport, pas un
  // message intermédiaire) ; interrompu, le dernier texte écrit sert de rapport partiel.
  const lastText = (m: Message) => m.role === "assistant" && (kind !== "done" || !!m.content.trim());
  const answer = [...rec.messages].reverse().find(lastText)?.content.trim() ?? "";
  const report = answer.length > MAX_REPORT_CHARS ? `${answer.slice(0, MAX_REPORT_CHARS)}\n${t("histTruncated")}` : answer;
  rec.status = kind === "done" ? "done" : kind === "error" ? "error" : "stopped";
  rec.endedAt = Date.now();
  rec.report = answer || undefined;
  tc.status = kind === "done" ? "done" : "error";
  tc.result =
    kind === "done"
      ? report || t("subagentNoReport")
      : `${t("subagentEndedEarly", { status: run.lastRun?.text() ?? t("unknown") })}${report ? `\n\n${report}` : ""}`;
  endRun(conv, run);
  redraw(lead, host, true);
  if (kind !== "denied") return false;
  // Refus : les autres sous-agents de la délégation s'arrêtent aussi.
  for (const r of activeRuns()) if (r.sub?.parent === lead) void stopRun(r);
  return true;
}

export async function runAgent() {
  const conv = state.current;
  if (!conv) return;
  // Une seule exécution par tâche (ou pour le fil principal).
  if (runOfTask(conv.id, conv.messages[conv.messages.length - 1]?.taskId)) return;
  const run = startRun(conv);
  conv.model = state.selectedModel;
  run.model = conv.model;
  const maxSteps = conv.kind === "code" ? Math.max(5, state.settings.maxSteps || 100) : MAX_CHAT_STEPS;
  const runStart = Date.now();
  run.busy = { requestId: "", msgId: "", stopped: false };
  run.lastRun = null;
  run.activity = { phase: t("preparing"), since: runStart, runStart, step: 1, maxSteps };
  beginRun(conv);
  updateComposerState();
  renderSidebar();
  // Rendu immédiat (message de l'utilisateur), même si l'exécution attend une place libre.
  if (shown(conv)) renderConversation();
  await saveConv(conv);
  await acquireSlot(run);
  // La durée affichée et le bilan ne comptent pas l'attente dans la file.
  const started = Date.now();
  if (run.activity) Object.assign(run.activity, { phase: t("preparing"), detail: undefined, since: started, runStart: started });
  try {
    await agentLoop(conv, run, maxSteps, started);
  } finally {
    // Échec avant la boucle (préparation) : l'exécution ne doit pas rester « occupée ».
    if (run.busy) {
      run.busy = null;
      run.activity = null;
      updateComposerState();
      renderActivity();
      renderSidebar();
    }
    releaseSlot();
    endRun(conv, run);
    forgetLive(conv);
  }
}

async function agentLoop(conv: Conversation, run: RunState, maxSteps: number, runStart: number) {
  if (conv.projectId && findProject(conv.projectId)?.files.length) {
    // Gros projets : seuls les extraits pertinents pour la dernière question sont joints.
    // (Sous-agent : sa consigne.)
    const question = run.sub
      ? (run.sub.rec.messages[0]?.content ?? "")
      : ([...conv.messages].reverse().find((m) => run.own.has(m.id) && m.role === "user" && !m.auto)?.content ?? "");
    setActivity(run, t("searchingProjectFiles"));
    try {
      // Modèle E2EE : pas de recherche sémantique (la question partirait en clair).
      state.projectCtx.set(pkey(run), await api.projectContext(conv.projectId, question, !!modelInfo(run.model)?.e2ee));
    } catch {
      state.projectCtx.delete(pkey(run));
    }
  }
  if (conv.kind === "code" && conv.workspace) {
    // Relu à chaque tâche : l'agent ou l'utilisateur ont pu modifier AGENTS.md.
    setActivity(run, t("readingInstructions"), workspaceLabel(conv.workspace).name);
    await loadInstructions(conv.workspace);
  }

  let tools: Awaited<ReturnType<typeof api.toolDefinitions>> = [];
  try {
    tools = await api.toolDefinitions(toolCtx(conv, pkey(run)));
    for (const t of tools) state.risks.set(t.definition.function.name, t.risk);
  } catch (e) {
    toast(`${t("toolsUnavailable")} ${errMsg(e)}`, true);
  }
  // Agent principal : il peut confier des parties du travail à des sous-agents.
  if (tools.length && canDelegate(conv, run)) {
    tools = [...tools, delegateToolDef()];
    state.risks.set(DELEGATE_TOOL, "read");
  }
  // Bulletin partagé : outil pour y laisser des notes (l'entrée est ouverte dans le `try`, pour être
  // toujours fermée par son `finally`).
  if (onBulletin(conv, run) && tools.length) {
    tools = [...tools, noteToolDef()];
    state.risks.set(NOTE_TOOL, "read");
  }

  let outcome: Omit<RunOutcome, "convId"> = { kind: "done", text: () => "", canContinue: false };
  let steps = 0;
  let nudges = 0;
  try {
    if (onBulletin(conv, run)) bulletinOpen(run, conv.workspace!, bulletinTitle(conv, run));
    repaint(conv, run);
    for (let step = 1; ; step++) {
      // Arrêtée pendant la préparation ou la file d'attente.
      if (run.busy?.stopped) {
        outcome = { kind: "stopped", text: () => t("stoppedOnRequest"), canContinue: true };
        break;
      }
      if (step > maxSteps) {
        outcome = { kind: "limit", text: () => `${t("stepLimit")} ${maxSteps} ${t("stepLimitSuffix")}`, canContinue: true };
        break;
      }
      steps = step;
      if (run.activity) run.activity.step = step;
      if (shouldCompact(conv, run)) {
        try {
          await compact(conv, run);
          repaint(conv, run);
        } catch (e) {
          toast(`${t("autoCompactFailed")} ${errMsg(e)}`, true);
        }
      }
      const msg: Message = { id: uid(), role: "assistant", content: "", model: run.model, createdAt: Date.now() };
      place(conv, run, msg);
      if (run.busy) run.busy.msgId = msg.id;
      redraw(run, msg, true);
      // Comparaison : le second modèle répond à la même question, en parallèle (sans outils).
      const cmp = step === 1 && conv.kind === "chat" && conv.compareModel && conv.compareModel !== run.model ? streamCompare(conv, run, msg, conv.compareModel) : null;
      const ok = await streamTurn(conv, run, msg, tools);
      await cmp;
      if (!msg.content && !msg.reasoning && !msg.toolCalls?.length && !msg.error && !msg.cancelled) {
        msg.error = t("emptyReply");
      }
      redraw(run, msg, true);
      await saveConv(conv);
      renderUsage();
      if (!ok) {
        const error = msg.error;
        outcome = run.busy?.stopped || msg.cancelled
          ? { kind: "stopped", text: () => t("stoppedOnRequest"), canContinue: true }
          : error?.startsWith(t("truncatedReply"))
            ? { kind: "truncated", text: () => t("truncatedTitle"), canContinue: true }
            : { kind: "error", text: () => `${t("errorInterrupted")} ${error ?? t("unknown")}`, canContinue: true };
        break;
      }
      if (!msg.toolCalls?.length) {
        // Réponse finale… ou action annoncée sans être exécutée : relance automatique.
        if (conv.kind === "code" && state.settings.autoContinue && nudges < MAX_AUTO_CONTINUE && looksUnfinished(msg.content)) {
          nudges++;
          place(conv, run, { id: uid(), role: "user", content: AUTO_CONTINUE_TEXT(), createdAt: Date.now(), auto: true });
          repaint(conv, run);
          continue;
        }
        break;
      }
      const res = await runToolCalls(conv, run, msg);
      if (res === "denied") {
        outcome = { kind: "denied", text: () => t("pausedRefused"), canContinue: false };
        break;
      }
      if (res === "stopped") {
        outcome = { kind: "stopped", text: () => t("stoppedOnRequest"), canContinue: true };
        break;
      }
    }
  } finally {
    const elapsedMs = Date.now() - runStart;
    const nSteps = steps;
    const stepsText = () => `${nSteps} ${nSteps > 1 ? t("stepsWord") : t("stepWord")}`;
    if (outcome.kind === "done") {
      const u = conversationUsage(conv, state.settings);
      const tokens = u.promptTokens + u.completionTokens;
      outcome.text = () => `${t("doneIn")} ${fmtDuration(elapsedMs)} · ${stepsText()} · ${fmtTokens(tokens)} ${t("tokensInConversation")}`;
    } else {
      const base = outcome.text;
      outcome.text = () => `${base()} (${fmtDuration(elapsedMs)}, ${stepsText()})`;
    }
    run.lastRun = { ...outcome, convId: conv.id, taskId: run.taskId };
    // Sous-agent : statut final enregistré avant la fin de l'exécution (carte et sauvegarde justes).
    if (run.sub) run.sub.rec.status = outcome.kind === "done" ? "done" : outcome.kind === "error" ? "error" : "stopped";
    run.busy = null;
    run.activity = null;
    for (const resolve of run.approvals.values()) resolve("deny");
    run.approvals.clear();
    const final = outcome.kind === "done" ? "done" : outcome.kind === "error" ? "error" : "stopped";
    setTaskStatus(conv, run, final);
    // Bulletin : l'entrée passe en « terminée » avec son bilan, gardé aussi dans la tâche. Bilan =
    // la réponse finale (dernier tour, sans appel d'outil) d'une exécution terminée ; aucun sinon
    // (« je vais réécrire api.ts » laisserait croire aux autres que c'est fait).
    const lastTurn = [...(run.sub ? run.sub.rec.messages : conv.messages)].reverse().find((m) => run.own.has(m.id) && m.role === "assistant");
    const answer = final === "done" && lastTurn && !lastTurn.toolCalls?.length ? lastTurn.content : "";
    const summary = bulletinClose(run, final, answer);
    const task = run.taskId && !run.sub ? conv.tasks?.find((x) => x.id === run.taskId) : undefined;
    if (task) task.summary = summary;
    // Dernier message de l'exécution, et fin du fil (ses actions dépendaient de cette exécution).
    const last = lastOwn(conv, run);
    if (last) redraw(run, last, true);
    const end = conv.messages[conv.messages.length - 1];
    if (end && end !== last && !run.sub) rerenderMessage(end, true);
    updateComposerState();
    renderActivity();
    renderSidebar();
    renderUsage();
    await saveConv(conv);
    checkBudget();
  }
}

// ---------------------------------------------------------------- génération d'images

/** Taille demandée : format imposé par le modèle, sinon largeur × hauteur (≈ 1 mégapixel). */
export function imageSize(info: ModelInfo | undefined, aspect: string): Pick<ImageRequest, "aspectRatio" | "resolution" | "width" | "height"> {
  const c = info?.constraints;
  if (c?.aspectRatios?.length) {
    return {
      aspectRatio: c.aspectRatios.includes(aspect) ? aspect : (c.defaultAspectRatio ?? c.aspectRatios[0]),
      ...(c.defaultResolution ? { resolution: c.defaultResolution } : {}),
    };
  }
  let [a, b] = aspect.split(":").map(Number);
  if (!(a > 0 && b > 0)) [a, b] = [1, 1];
  const div = c?.widthHeightDivisor || 16;
  const w = Math.sqrt((1024 * 1024 * a) / b);
  const h = (w * b) / a;
  const scale = Math.min(1, 1280 / Math.max(w, h));
  const round = (n: number) => Math.max(div, Math.round((n * scale) / div) * div);
  return { width: round(w), height: round(h) };
}

/**
 * Tâche de génération (image, retouche…) affichée comme une réponse : activité, arrêt, bilan.
 * `job` remplit le message et renvoie le texte du bilan (fonction : suit la langue de l'interface).
 */
export async function runMediaJob(
  phase: string,
  detail: string,
  model: string,
  job: (requestId: string, msg: Message, run: RunState) => Promise<() => string>,
): Promise<Message | null> {
  const conv = state.current;
  if (!conv || runOfTask(conv.id, conv.messages[conv.messages.length - 1]?.taskId)) return null;
  const run = startRun(conv);
  const msg: Message = { id: uid(), role: "assistant", content: "", model, createdAt: Date.now() };
  place(conv, run, msg);
  const requestId = uid();
  const runStart = Date.now();
  run.busy = { requestId, msgId: msg.id, stopped: false };
  run.lastRun = null;
  run.activity = { phase, detail, since: runStart, runStart, step: 1, maxSteps: 1 };
  beginRun(conv);
  updateComposerState();
  renderSidebar();
  if (shown(conv)) renderConversation();
  await saveConv(conv);
  await acquireSlot(run);
  const started = Date.now();
  if (run.activity) Object.assign(run.activity, { phase, detail, since: started, runStart: started });
  let outcome: Omit<RunOutcome, "convId">;
  try {
    if (run.busy?.stopped) throw new Error(t("stoppedOnRequest"));
    const text = await job(requestId, msg, run);
    const elapsedMs = Date.now() - started;
    outcome = { kind: "done", text: () => t("doneAfter", { text: text(), duration: fmtDuration(elapsedMs) }), canContinue: false };
  } catch (e) {
    if (run.busy?.stopped) {
      msg.cancelled = true;
      outcome = { kind: "stopped", text: () => t("stoppedOnRequest"), canContinue: false };
    } else {
      const error = errMsg(e);
      msg.error = error;
      outcome = { kind: "error", text: () => `${t("failedWord")} ${error}`, canContinue: false };
    }
  }
  run.lastRun = { ...outcome, convId: conv.id, taskId: run.taskId };
  run.busy = null;
  run.activity = null;
  releaseSlot();
  setTaskStatus(conv, run, outcome.kind === "done" ? "done" : outcome.kind === "error" ? "error" : "stopped");
  rerenderMessage(msg, true);
  updateComposerState();
  renderActivity();
  renderSidebar();
  await saveConv(conv);
  endRun(conv, run);
  forgetLive(conv);
  checkBudget();
  return msg.error || msg.cancelled ? null : msg;
}

/** Génère une ou plusieurs images à partir du dernier message de l'utilisateur. */
export async function runImage() {
  const conv = state.current;
  if (!conv) return;
  const prompt = [...conv.messages].reverse().find((m) => m.role === "user")?.content.trim() ?? "";
  const model = state.selectedImageModel || autoModel("image");
  const info = state.imageModels.find((m) => m.id === model);
  const variants = Math.min(4, Math.max(1, state.imageVariants || state.settings.imageVariants || 1));
  // Graine choisie (réutilisée) ou tirée au hasard, gardée pour pouvoir la réutiliser.
  const seed = state.lockedSeed ?? Math.floor(Math.random() * 2 ** 31);
  await runMediaJob(t("generatingImage"), info?.name ?? model, model, async (requestId, msg, _run) => {
    const limit = info?.constraints?.promptCharacterLimit;
    if (!prompt) throw new Error(t("describeImage"));
    if (limit && prompt.length > limit) throw new Error(`${t("promptTooLong")} ${model} : ${prompt.length} ${t("promptTooLongMid")} ${limit} ${t("promptTooLongMax")}`);
    const res = await api.generateImage(requestId, {
      model,
      prompt,
      negativePrompt: state.settings.imageNegativePrompt,
      ...imageSize(info, state.imageAspect || state.settings.imageAspect),
      safeMode: state.settings.imageSafeMode,
      hideWatermark: state.settings.imageHideWatermark,
      variants,
      seed,
    });
    msg.generated = res.images;
    msg.seed = seed;
    if (res.blurred) msg.blurred = true;
    const count = res.images.length;
    const blurred = res.blurred;
    return () => {
      const cost = info?.imagePrice ? ` · ${fmtCost(info.imagePrice * count)}` : "";
      return `${count > 1 ? `${count} ${t("imagesGenerated")}` : t("imageGenerated")}${cost}${blurred ? ` · ${t("blurredBySafeMode")}` : ""}`;
    };
  });
}

/** Vidéo ou musique : mise en file chez Venice, suivi de la progression, média enregistré localement. */
export async function runQueued(kind: "video" | "music") {
  const conv = state.current;
  if (!conv) return;
  const last = [...conv.messages].reverse().find((m) => m.role === "user");
  let prompt = last?.content.trim() ?? "";
  const model = kind === "video" ? state.selectedVideoModel || autoModel("video") : state.selectedMusicModel || autoModel("music");
  const info = (kind === "video" ? state.videoModels : state.musicModels).find((m) => m.id === model);
  const spec = (info?.spec ?? {}) as Record<string, unknown>;
  const o = state.mediaOpts;
  const request: Record<string, unknown> = { model };
  if (kind === "video") {
    const c = (spec.constraints ?? {}) as { durations?: string[]; aspect_ratios?: string[]; resolutions?: string[]; model_type?: string; audio_configurable?: boolean };
    const pick = (v: string, list?: string[]) => (list?.length ? (list.includes(v) ? v : list[0]) : undefined);
    request.prompt = prompt;
    request.duration = pick(o.duration, c.durations) ?? (o.duration || "5s");
    const aspect = pick(o.aspect, c.aspect_ratios);
    const resolution = pick(o.resolution, c.resolutions);
    if (aspect) request.aspect_ratio = aspect;
    if (resolution) request.resolution = resolution;
    if (c.audio_configurable) request.audio = o.audio;
    const image = last?.images?.[0];
    if (image) request.image_url = image;
    if (c.model_type === "image-to-video" && !image) {
      toast(t("videoNeedsImage"), true);
      return;
    }
  } else {
    // « Paroles : » sur une ligne sépare la description des paroles.
    const [desc, lyrics] = prompt.split(/^\s*paroles\s*:\s*$/im);
    prompt = desc.trim();
    request.prompt = prompt;
    if (lyrics?.trim() && spec.supports_lyrics) request.lyrics_prompt = lyrics.trim();
    if (o.duration && (spec.duration_options || spec.max_duration)) request.duration_seconds = Number(o.duration);
    if (o.instrumental && spec.supports_force_instrumental) request.force_instrumental = true;
  }
  let quote: number | undefined;
  await runMediaJob(kind === "video" ? t("generatingVideo") : t("generatingAudio"), info?.name ?? model, model, async (requestId, msg, run) => {
    if (!prompt && !request.image_url) throw new Error(t("describeWhat"));
    const ref = await api.generateMedia(requestId, kind === "video" ? "video" : "audio", request, (p) => {
      if (p.stage === "quote") quote = p.quote;
      const cost = quote ? ` · ${fmtCost(quote)}` : "";
      if (p.stage === "queued") setActivity(run, kind === "video" ? t("videoQueued") : t("audioQueued"), `${info?.name ?? model}${cost}`);
      if (p.stage === "processing") {
        const eta = p.average ? ` ${t("overApprox")} ~${Math.round(p.average / 1000)} s` : "";
        setActivity(run, kind === "video" ? t("generatingVideo") : t("generatingAudio"), `${Math.round((p.elapsed ?? 0) / 1000)} s${eta}${cost}`);
      }
    });
    msg.media = { ...ref, kind: kind === "video" ? "video" : "audio" };
    const finalQuote = quote;
    return () => `${t(kind === "video" ? "videoGenerated" : "audioGenerated")}${finalQuote ? ` · ${fmtCost(finalQuote)}` : ""}`;
  });
}

// Clés i18n (et non textes) : le libellé suit la langue choisie après le chargement du module.
const TRANSFORM_KEY = {
  upscale2: "upscale2",
  upscale4: "upscale4",
  background: "removeBackground",
  edit: "editWord",
} as const;
export type ImageOp = keyof typeof TRANSFORM_KEY;
const transformLabel = (op: ImageOp) => t(TRANSFORM_KEY[op]);

/** Retouche une image ; le résultat est ajouté à la conversation et renvoyé (data URL). */
export async function runTransform(op: ImageOp, src: string, prompt = ""): Promise<string | null> {
  const conv = state.current;
  if (!conv || state.busy) return null;
  const label = op === "edit" ? `${t("editImage")} ${prompt}` : transformLabel(op);
  const model = op === "edit" ? state.settings.imageEditModel || autoModel("edit") : op === "background" ? "background-remove" : "upscale";
  // L'image d'origine accompagne la demande, mais n'est jamais envoyée au modèle de texte.
  conv.messages.push({ id: uid(), role: "user", content: label, createdAt: Date.now(), images: [src], imageOp: true });
  const msg = await runMediaJob(`${transformLabel(op)}…`, op === "edit" ? model : "", model, async (requestId, m, _run) => {
    m.generated = [await api.transformImage(requestId, { op, image: src, prompt, model })];
    return () => (op === "edit" ? t("imageEdited") : t("transformDone", { label: transformLabel(op) }));
  });
  return msg?.generated?.[0] ?? null;
}

/** Arrête l'exécution de la conversation affichée (Échap, bouton d'arrêt). */
export async function stop() {
  const run = state.current ? runFor(state.current.id) : undefined;
  // Sous-agent suivi : Échap arrête son agent principal, donc tout l'ensemble.
  if (run) await stopRun(run.sub?.parent ?? run);
}

/** Arrête une exécution, affichée ou non (panneau des tâches, suppression de conversation). */
export async function stopRun(run: RunState) {
  const b = run.busy;
  if (!b) return;
  b.stopped = true;
  // Arrêter un agent principal arrête aussi ses sous-agents.
  for (const r of activeRuns()) if (r.sub?.parent === run) void stopRun(r);
  for (const resolve of [...run.approvals.values()]) resolve("deny");
  // En file d'attente : on la laisse passer, elle constate l'arrêt et se termine aussitôt.
  const i = waiting.findIndex((w) => w.run === run);
  if (i >= 0) {
    running++;
    waiting.splice(i, 1)[0].go();
  }
  for (const id of [b.requestId, ...(b.extra ?? [])]) if (id) await api.cancel(id).catch(() => {});
  runsChanged();
}

/** Arrête toutes les exécutions en cours. */
export const stopAll = () => Promise.all(activeRuns().map(stopRun));


el.composer.addEventListener("submit", (e) => {
  e.preventDefault();
  send();
});
el.input.addEventListener("input", () => {
  autoGrow(el.input);
  if (state.busy) updateComposerState();
});
el.input.addEventListener("keydown", (e) => {
  if (e.key !== "Enter" || e.isComposing) return;
  const mod = e.ctrlKey || e.metaKey;
  if ((state.settings.sendOnEnter && !e.shiftKey) || mod) {
    e.preventDefault();
    send();
  }
});
el.modelSelect.addEventListener("change", () => {
  const v = el.modelSelect.value;
  if (state.mediaMode === "image") state.selectedImageModel = v;
  else if (state.mediaMode === "video") state.selectedVideoModel = v;
  else if (state.mediaMode === "music") state.selectedMusicModel = v;
  else state.selectedModel = v;
  renderChrome();
  el.modelSelect.title = modelTitle(modelsOf(state.mediaMode === "music" ? "music" : state.mediaMode === "video" ? "video" : state.imageMode ? "image" : "text").find((m) => m.id === v));
  renderUsage();
});
el.exportBtn.addEventListener("click", async () => {
  if (!state.current) return;
  try {
    if (await api.exportConversation(state.current.id)) toast(t("conversationExported"));
  } catch (e) {
    toast(errMsg(e), true);
  }
});
