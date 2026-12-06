// Fil de la conversation : accueil, rendu des messages, édition et régénération.
import { AGENT_ICON, INIT_AGENTS_PROMPT, toolCardHtml } from "./agent";
import { api, type Citation, type Conversation, type Message, type Risk, type SubagentRec, type ToolCallRec } from "./api";
import { escapeHtml, renderMarkdown, safeImageSrc } from "./markdown";
import { openSshDialog, workspaceLabel } from "./ssh-ui";
import { findProject, openProjectDialog, projectChars } from "./projects-ui";
import { el, FULL_PROJECT_CHARS, opts, runFor, runOfTask, runsOf, state } from "./state";
import { autoGrow, copy, fillTopModelSelect, icons, isVenice, toast } from "./ui";
import { chooseWorkspace, renderChrome, selectWorkspace, updateComposerState } from "./chrome";
import { renderActivity, runAgent, runImage, runQueued, runsChanged, runTransform, runTurn, saveCurrent, stopRun } from "./run";
import { fork, switchBranch } from "./branches";
import { initSpeech, speak, speakingId } from "./speech";
import { openLightbox } from "./lightbox";
import { openSettings } from "./settings-ui";
import { locale, t } from "./i18n";

// ---------------------------------------------------------------- messages

export function renderWelcome() {
  if (!state.keyConfigured) {
    el.messages.innerHTML = `<div class="welcome"><h2>${t("welcome")}</h2>
      <p>${t("welcomeStart")}</p>
      <p class="muted small">${t("welcomeKeyStays")}</p>
      <p><button class="btn-primary" data-open-settings>${t("configureApiKey")}</button></p>
      <p class="muted small"><a href="https://venice.ai/settings/api" data-external>${t("createKey")}</a></p>
    </div>`;
    return;
  }
  if (state.mode === "code") {
    const ws = state.draft.workspace;
    const recent = state.workspaces
      .filter((w) => w !== ws)
      .slice(0, 8)
      .map((w) => {
        const l = workspaceLabel(w);
        return `<button class="ws-item" data-ws="${escapeHtml(w)}" title="${escapeHtml(l.detail)}">${l.remote ? icons.server : icons.folder}<span>${escapeHtml(l.name)}</span><small>${escapeHtml(l.detail)}</small></button>`;
      })
      .join("");
    const cur = ws ? workspaceLabel(ws) : null;
    const selected = cur
      ? `<div class="ws-current selected">${cur.remote ? icons.server : icons.folder}<div><small class="ws-tag">${t("sessionFolder")}</small><strong>${escapeHtml(cur.name)}</strong><small>${escapeHtml(cur.detail)}</small></div></div>
         ${instrHint(ws!)}`
      : "";
    el.messages.innerHTML = `<div class="welcome code">
      <h2>${t("newCodeSession")}</h2>
      <p>${cur ? t("codeSessionSelected") : t("codeSessionChoose")}</p>
      ${selected}
      <div class="ws-choices">
        <button class="ws-choice" data-pick-ws>${icons.folder}<strong>${t("localFolder")}</strong><small>${t("localFolderDesc")}</small></button>
        <button class="ws-choice" data-ssh>${icons.server}<strong>${t("sshServer")}</strong><small>${t("sshServerDesc")}</small></button>
      </div>
      ${projectBanner()}
      ${recent ? `<div class="ws-recent"><div class="group">${t("recentFolders")}</div>${recent}</div>` : ""}
      <p class="muted small center">${t("codeApprovalNote")}</p>
    </div>`;
    return;
  }
  const hour = new Date().getHours();
  const greet = hour < 6 || hour >= 18 ? t("goodEvening") : t("goodMorning");
  const p = findProject(state.draft.projectId);
  el.messages.innerHTML = p
    ? `<div class="welcome"><h2>${escapeHtml(p.name)}</h2><p>${t("newConvInProject")}</p>${projectBanner()}</div>`
    : state.mediaMode === "video"
      ? `<div class="welcome"><h2>${t("videoGenWelcome")}</h2><p>${t("videoGenDesc")}</p></div>`
      : state.mediaMode === "music"
        ? `<div class="welcome"><h2>${t("musicGenWelcome")}</h2><p>${t("musicGenDesc")}</p></div>`
        : state.imageMode
      ? `<div class="welcome"><h2>${t("imageGenWelcome")}</h2><p>${t("imageGenDesc")}</p></div>`
      : `<div class="welcome"><h2>${greet} 👋</h2><p>${t("howCanIHelp")}</p></div>`;
}

function instrHint(ws: string): string {
  const files = state.instructions.get(ws);
  if (!files) return "";
  if (files.length) {
    return `<p class="instr-hint">✓ ${t("instrLoaded")} <strong>${files.map((f) => escapeHtml(f.name)).join(", ")}</strong></p>`;
  }
  return `<p class="instr-hint">${t("noAgentsMd")} <code>AGENTS.md</code>${t("noAgentsMd2")}
    <button class="btn-ghost sm" data-init-agents>${t("letAgentGenerate")}</button></p>`;
}

function projectBanner(): string {
  const p = findProject(state.draft.projectId);
  if (!p) return "";
  const n = p.files.length;
  const bits = [
    p.instructions.trim() ? t("projectConsignes") : "",
    n ? `${n} ${n > 1 ? t("referenceFilesSmall") : t("referenceFile")}` : "",
    p.workspace ? `${t("folderWord")} ${workspaceLabel(p.workspace).name}` : "",
    projectChars(p) > FULL_PROJECT_CHARS
      ? t("localExcerptSearch")
      : `≈ ${Math.round(projectChars(p) / 3.5).toLocaleString(locale())} ${t("ctxTokensApprox")}`,
  ].filter(Boolean);
  return `<div class="project-banner">${icons.folder}<div><strong>${t("projectBannerTitle")} ${escapeHtml(p.name)}</strong><small>${bits.join(" · ")}</small></div>
    <button class="btn-ghost sm" data-edit-project>${t("edit")}</button></div>`;
}

/** `nested` : message du déroulé d'un sous-agent (dans sa carte), sans actions. */
function messageHtml(m: Message, next: Message | undefined, nested = false): string {
  // Identifiants et images viennent du stockage ou d'imports : toujours échappés / validés.
  const id = escapeHtml(String(m.id));
  if (m.role === "user" && m.auto) {
    return `<div class="msg auto" data-id="${id}">↻ ${t("autoRetry")}</div>`;
  }
  if (m.role === "user") {
    const imgs = (m.images ?? [])
      .map((raw) => safeImageSrc(raw))
      .map((src) => (src ? `<img src="${src}" alt="${t("attachedImage")}" />` : ""))
      .join("");
    const files = (m.files ?? []).map((f) => `<span class="chip">${icons.file}${escapeHtml(f.name)}</span>`).join("");
    return `<div class="msg user" data-id="${id}">
      ${imgs || files ? `<div class="msg-attachments">${imgs}${files}</div>` : ""}
      <div class="bubble">${escapeHtml(m.content).replace(/\n/g, "<br>")}</div>
      ${branchNav(m)}
      <div class="msg-actions">
        <button class="icon-btn sm" data-act="copy" title="${t("copy")}">${icons.copy}</button>
        <button class="icon-btn sm" data-act="edit" title="${t("editAndResend")}">${icons.edit}</button>
      </div>
    </div>`;
  }
  // En cours d'écriture par l'une des exécutions (tâches) de la conversation affichée.
  const streaming = !!state.current && runsOf(state.current.id).some((r) => r.busy?.msgId === m.id);
  const reasoning = m.reasoning
    ? `<details class="reasoning"${streaming && !m.content ? " open" : ""}><summary>${t("reasoning")}</summary><div class="md">${renderMarkdown(m.reasoning)}</div></details>`
    : "";
  const tools = (m.toolCalls ?? [])
    .map((tc) => (tc.subagent ? subagentCardHtml(tc, tc.subagent) : toolCardHtml(tc, state.risks.get(tc.name) ?? guessRisk(tc.name))))
    .join("");
  const generated = (m.generated ?? [])
    .map((raw, i) => {
      const src = safeImageSrc(raw);
      return src
        ? `<figure class="gen-image"><img src="${src}" alt="${t("generatedImage")}" /><button class="icon-btn sm" data-save-image="${i}" title="${t("saveImage")}">${icons.download}</button></figure>`
        : "";
    })
    .join("");
  const body = m.content
    ? renderMarkdown(withCitationLinks(m.content, m.citations))
    : streaming && !m.reasoning && !tools ? '<span class="typing"><i></i><i></i><i></i></span>' : "";
  const meta = [m.model, m.e2ee ? `🔐 ${t("e2eeEncrypted")}` : "", m.usage ? `${m.usage.promptTokens} → ${m.usage.completionTokens} ${t("tokensWord")}` : "", m.seed != null ? `${t("seedWord")} ${m.seed}` : "", m.blurred ? t("safeModeBlurred") : "", m.cancelled ? t("interrupted") : ""]
    .filter(Boolean)
    .join(" · ");
  // (Déroulé d'un sous-agent : pas de « Réessayer », le message n'est pas dans le fil.)
  const error = m.error
    ? `<div class="msg-error">${escapeHtml(m.error)}${nested ? "" : ` <button class="btn-ghost sm" data-act="retry">${t("retry")}</button>`}</div>`
    : "";
  const endOfTurn = !next || next.role === "user";
  // Pendant l'exécution, le dernier message n'a pas encore d'actions (copier, régénérer…).
  const speaking = speakingId() === m.id;
  const canSpeak = isVenice() && !m.generated?.length && !m.media && !!m.content.trim();
  const actions = nested || streaming || !endOfTurn || (state.busy && !next)
    ? ""
    : `<div class="msg-actions">
        ${m.generated?.length || m.media ? "" : `<button class="icon-btn sm" data-act="copy" title="${t("copy")}">${icons.copy}</button>`}
        ${canSpeak ? `<button class="icon-btn sm${speaking ? " on" : ""}" data-act="speak" title="${speaking ? t("stopReading") : t("readAloud")}">${speaking ? icons.stop : icons.speaker}</button>` : ""}
        ${m.seed != null ? `<button class="icon-btn sm" data-act="seed" title="${t("reuseSeed")} ${escapeHtml(String(m.seed))} ${t("reuseSeedDesc")}">${icons.seed}</button>` : ""}
        ${!next && !isImageOp(m) ? `<button class="icon-btn sm" data-act="retry" title="${m.generated?.length ? t("generateAnother") : m.media ? t("generateAgain") : t("regenerate")}">${icons.retry}</button>` : ""}
        <span class="meta">${escapeHtml(meta)}</span>
      </div>`;
  const main = `${reasoning}${body ? `<div class="md">${body}</div>` : ""}${generated ? `<div class="gen-images">${generated}</div>` : ""}${m.media ? mediaHtml(m) : ""}${sourcesHtml(m.citations)}${tools ? `<div class="tools">${tools}</div>` : ""}${error}`;
  return `<div class="msg assistant${streaming ? " streaming" : ""}${nested ? " nested" : ""}" data-id="${id}">
    ${m.compare ? compareHtml(m, main, streaming) : main}${actions}
  </div>`;
}

// ---------------------------------------------------------------- sous-agents

/** Statut affiché d'un sous-agent : celui de son exécution s'il tourne, sinon celui enregistré. */
function subagentStatus(rec: SubagentRec): string {
  const run = state.current ? runOfTask(state.current.id, rec.id) : undefined;
  if (run) return run.approvals.size ? "waiting" : run.queued ? "queued" : "running";
  const s: string = rec.status;
  if (s === "running" || s === "waiting" || s === "queued") return "stopped";
  return s === "stopped" || s === "error" ? s : "done";
}

const isActive = (status: string) => status === "running" || status === "waiting" || status === "queued";

function subagentHeadHtml(rec: SubagentRec): string {
  const status = subagentStatus(rec);
  return `<div class="subagent-head" data-status="${status}">
    ${AGENT_ICON}
    <span class="subagent-label">${escapeHtml(t("subagentLabel"))}</span>
    <span class="subagent-title">${escapeHtml(rec.title || t("taskUntitled"))}</span>
    <span class="subagent-status">${escapeHtml(t(TASK_STATUS_KEY[status] ?? "taskStatusDone"))}</span>
    ${isActive(status) ? `<button type="button" class="icon-btn sm" data-subagent-stop title="${escapeHtml(t("subagentStop"))}" aria-label="${escapeHtml(t("subagentStop"))}">${icons.stop}</button>` : ""}
  </div>`;
}

/** Étape en cours d'un sous-agent actif (phase et détail de son activité). */
function subagentActivity(rec: SubagentRec): string {
  const a = state.current ? runOfTask(state.current.id, rec.id)?.activity : undefined;
  return a ? [a.phase, a.detail].filter(Boolean).join(" · ") : "";
}

/**
 * Carte d'un sous-agent dans le tour de l'agent principal : titre, statut, arrêt, étape en cours,
 * déroulé repliable (consigne puis tours) et rapport final. Une approbation en attente ouvre le
 * déroulé, où se trouve sa carte.
 */
function subagentCardHtml(tc: ToolCallRec, rec: SubagentRec): string {
  const id = escapeHtml(rec.id);
  const status = subagentStatus(rec);
  const log = rec.messages.slice(1);
  const steps = log.filter((m) => m.role === "assistant").length;
  const brief = `<div class="subagent-brief"><div class="tool-label">${escapeHtml(t("subagentBrief"))}</div><div class="md">${renderMarkdown(rec.messages[0]?.content ?? "")}</div></div>`;
  const body = log.map((m, i) => messageHtml(m, log[i + 1], true)).join("");
  // (La carte d'approbation est dessinée avant que la demande soit enregistrée dans l'exécution.)
  const waiting = status === "waiting" || (isActive(status) && log.some((m) => m.toolCalls?.some((x) => x.status === "pending")));
  const report =
    !isActive(status) && rec.report
      ? `<details class="subagent-report" data-key="report:${id}"><summary>${escapeHtml(t("subagentReport"))}</summary><div class="md">${renderMarkdown(rec.report)}</div></details>`
      : "";
  return `<div class="tool subagent" data-tc="${escapeHtml(tc.id)}" data-subagent="${id}">
    ${subagentHeadHtml(rec)}
    <div class="subagent-activity" data-sub-activity>${escapeHtml(subagentActivity(rec))}</div>
    <details class="subagent-log" data-key="log:${id}"${waiting ? " open data-keep-open" : ""}><summary>${escapeHtml(t("subagentTranscript", { n: steps }))}</summary>${brief}${body}</details>
    ${report}
  </div>`;
}

/**
 * Mise à jour d'un sous-agent pendant qu'il travaille : seuls ses messages modifiés (ou nouveaux)
 * sont redessinés dans sa carte, une fois par frame. Le reste du tour de l'agent principal —
 * cartes voisines, boutons d'approbation et d'arrêt, déroulé déplié et son défilement — reste en
 * place : un clic n'est jamais perdu parce que l'élément a été remplacé entre l'appui et le relâché.
 */
const subDirty = new Map<string, { host: Message; rec: SubagentRec; msgs: Set<Message> }>();
let subRaf = false;
export function rerenderSubagent(host: Message, rec: SubagentRec, msg?: Message, force = false) {
  const entry = subDirty.get(rec.id) ?? { host, rec, msgs: new Set<Message>() };
  if (msg) entry.msgs.add(msg);
  subDirty.set(rec.id, entry);
  if (force) return drawSubagents();
  if (!subRaf) {
    subRaf = true;
    requestAnimationFrame(drawSubagents);
  }
}

function drawSubagents() {
  subRaf = false;
  const c = state.current;
  const stick = nearBottom();
  for (const { host, rec, msgs } of subDirty.values()) {
    if (!c || !c.messages.includes(host)) continue;
    const card = el.messages.querySelector<HTMLElement>(`.subagent[data-subagent="${CSS.escape(rec.id)}"]`);
    const log = card?.querySelector<HTMLDetailsElement>(":scope > .subagent-log");
    if (!card || !log) {
      // Carte pas encore dessinée : le message entier.
      rerenderMessage(host, true);
      continue;
    }
    const items = rec.messages.slice(1);
    let prev: Element | null = log.querySelector(":scope > .subagent-brief");
    items.forEach((m, i) => {
      const node = log.querySelector(`:scope > .msg[data-id="${CSS.escape(String(m.id))}"]`);
      if (!node) {
        (prev ?? log.lastElementChild)?.insertAdjacentHTML("afterend", messageHtml(m, items[i + 1], true));
      } else if (msgs.has(m)) {
        const open = detailsState(node);
        node.outerHTML = messageHtml(m, items[i + 1], true);
        const fresh = log.querySelector(`:scope > .msg[data-id="${CSS.escape(String(m.id))}"]`);
        if (fresh) restoreDetails(fresh, open);
      }
      prev = log.querySelector(`:scope > .msg[data-id="${CSS.escape(String(m.id))}"]`) ?? prev;
    });
    const summary = log.querySelector(":scope > summary");
    if (summary) summary.textContent = t("subagentTranscript", { n: items.filter((m) => m.role === "assistant").length });
    // Approbation demandée : le déroulé s'ouvre sur sa carte.
    if (items.some((m) => m.toolCalls?.some((x) => x.status === "pending"))) log.open = true;
    refreshSubagentCard(card, rec);
  }
  subDirty.clear();
  if (stick) scrollBottom();
}

/** Statut et étape en cours d'une carte de sous-agent (l'en-tête n'est refait que s'il change). */
function refreshSubagentCard(card: HTMLElement, rec: SubagentRec) {
  const head = card.querySelector<HTMLElement>(".subagent-head");
  if (head && head.dataset.status !== subagentStatus(rec)) head.outerHTML = subagentHeadHtml(rec);
  const act = card.querySelector<HTMLElement>("[data-sub-activity]");
  if (act) act.textContent = subagentActivity(rec);
}

/** Rafraîchit les cartes de sous-agents (statut, étape en cours) sans redessiner les messages. */
function refreshSubagents() {
  const c = state.current;
  if (!c) return;
  el.messages.querySelectorAll<HTMLElement>(".subagent[data-subagent]").forEach((card) => {
    const rec = findSubagent(c, card.dataset.subagent!);
    if (rec) refreshSubagentCard(card, rec);
  });
}
window.addEventListener("venice:runs", refreshSubagents);

/** Sous-agent d'une conversation, par identifiant. */
function findSubagent(c: Conversation, id: string): SubagentRec | undefined {
  for (const m of c.messages) for (const tc of m.toolCalls ?? []) if (tc.subagent?.id === id) return tc.subagent;
  return undefined;
}

/** Appels de source « ^1^ » ou « ^1,2^ » de la recherche Venice → liens vers les sources. */
export function withCitationLinks(text: string, citations?: Citation[]): string {
  if (!citations?.length) return text;
  return text.replace(/\^(\d+(?:\s*,\s*\d+)*)\^/g, (all, nums: string) => {
    const links = nums
      .split(",")
      .map((n) => Number(n.trim()))
      .map((n) => (citations[n - 1] ? `[[${n}]](${citations[n - 1].url.replace(/\)/g, "%29")})` : ""))
      .filter(Boolean);
    return links.length ? links.join("") : all;
  });
}

function sourcesHtml(citations?: Citation[]): string {
  if (!citations?.length) return "";
  const host = (u: string) => {
    try {
      return new URL(u).hostname.replace(/^www\./, "");
    } catch {
      return u;
    }
  };
  const items = citations
    .map((c, i) => `<li><a href="${escapeHtml(c.url)}" data-external title="${escapeHtml(c.url)}"><span class="src-n">${i + 1}</span>${escapeHtml(c.title)}<small>${escapeHtml(host(c.url))}${c.date ? ` · ${escapeHtml(c.date.slice(0, 10))}` : ""}</small></a></li>`)
    .join("");
  return `<details class="sources"><summary>${citations.length} ${citations.length > 1 ? t("webSourcesPlural") : t("webSources")}</summary><ol>${items}</ol></details>`;
}

// ---------------------------------------------------------------- vidéos et sons générés

/** URL locales (blob) des médias déjà chargés. */
const mediaUrls = new Map<string, string>();
const mediaLoading = new Set<string>();

function mediaHtml(m: Message): string {
  const media = m.media!;
  const url = mediaUrls.get(media.id);
  if (!url) {
    loadMedia(m);
    return `<div class="gen-media loading">${t("loadingMedia")}</div>`;
  }
  const player = media.kind === "video" ? `<video controls preload="metadata" src="${url}"></video>` : `<audio controls preload="metadata" src="${url}"></audio>`;
  const mb = (media.size / 1048576).toLocaleString(locale(), { maximumFractionDigits: 1 });
  return `<div class="gen-media ${media.kind === "video" ? "video" : "audio"}">${player}<div class="row"><button class="btn-ghost sm" data-act="media-save">${icons.download} ${t("saveWord")}</button><span class="muted small">${t("megabytes", { n: mb })} · ${t("storedOnDevice")}</span></div></div>`;
}

/** Lit le média (déchiffré par Rust) et l'expose à la WebView sous forme d'URL blob. */
async function loadMedia(m: Message) {
  const id = m.media!.id;
  if (mediaLoading.has(id)) return;
  mediaLoading.add(id);
  try {
    const bin = atob(await api.mediaRead(id));
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    mediaUrls.set(id, URL.createObjectURL(new Blob([bytes], { type: m.media!.mime })));
    rerenderMessage(m);
  } catch (e) {
    toast(t("mediaUnreadable") + ` ${e instanceof Error ? e.message : String(e)}`, true);
  } finally {
    mediaLoading.delete(id);
  }
}

const mediaExt = (mime: string) => (mime.includes("mp4") ? "mp4" : mime.includes("webm") ? "webm" : mime.includes("wav") ? "wav" : mime.includes("flac") ? "flac" : mime.includes("mpeg") || mime.includes("mp3") ? "mp3" : "bin");

/** Deux réponses côte à côte : modèle principal et modèle comparé. */
function compareHtml(m: Message, main: string, streaming: boolean): string {
  const c = m.compare!;
  const body = c.content
    ? `<div class="md">${renderMarkdown(c.content)}</div>`
    : streaming && !c.error ? '<span class="typing"><i></i><i></i><i></i></span>' : "";
  const reasoning = c.reasoning ? `<details class="reasoning"><summary>${t("reasoning")}</summary><div class="md">${renderMarkdown(c.reasoning)}</div></details>` : "";
  const keep = !streaming && !m.toolCalls?.length && c.content ? `<button class="btn-ghost sm" data-act="keep-compare" title="${t("continueWithAnswer")}">${t("keepThisAnswer")}</button>` : "";
  return `<div class="compare-grid">
    <div class="cmp-col"><div class="cmp-head"><strong>${escapeHtml(m.model ?? "")}</strong></div>${main}</div>
    <div class="cmp-col"><div class="cmp-head"><strong>${escapeHtml(c.model)}</strong>${keep}</div>${reasoning}${body}${c.error ? `<div class="msg-error">${escapeHtml(c.error)}</div>` : ""}</div>
  </div>`;
}

/** Navigation entre les versions d'un message (‹ 2/3 ›). */
function branchNav(m: Message): string {
  const n = m.branches?.length ?? 0;
  if (n < 2) return "";
  const i = m.branch ?? 0;
  return `<span class="branch-nav" title="${t("versionsTitle")}">
    <button class="icon-btn sm" data-act="branch-prev"${i === 0 ? " disabled" : ""} title="${t("prevVersion")}">‹</button>
    <span>${i + 1}/${n}</span>
    <button class="icon-btn sm" data-act="branch-next"${i === n - 1 ? " disabled" : ""} title="${t("nextVersion")}">›</button>
  </span>`;
}

/**
 * Risque déduit du nom quand la définition n'est pas (encore) chargée.
 * Un outil non déclaré est traité comme une commande (« exec ») : toujours approuvé.
 */
export function guessRisk(name: string): Risk {
  if (name === "write_file" || name === "edit_file") return "write";
  if (name === "run_command") return "exec";
  if (name === "fetch_url" || name === "web_search") return "net";
  if (name.startsWith("mcp_")) return "mcp";
  if (["list_files", "read_file", "search_files", "git_status", "git_diff", "git_log", "search_project_files"].includes(name)) return "read";
  return "exec";
}

const nearBottom = () => el.messages.scrollHeight - el.messages.scrollTop - el.messages.clientHeight < 120;
export const scrollBottom = () => (el.messages.scrollTop = el.messages.scrollHeight);

export function renderConversation() {
  renderChrome();
  const c = state.current;
  if (!c || c.messages.length === 0) return renderWelcome();
  const divider = (i: number) =>
    c.compaction && c.compaction.upto === i
      ? `<details class="compaction"><summary>${t("labelColon", { label: `${t("compactedAt")} ${new Date(c.compaction.at).toLocaleString(locale())}`, text: t("compactionSummary") })}</summary><div class="md">${renderMarkdown(c.compaction.summary)}</div></details>`
      : "";
  // Tâches parallèles : chaque bloc contigu de messages d'une tâche est regroupé sous un en-tête.
  let html = "";
  c.messages.forEach((m, i) => {
    const prev = c.messages[i - 1];
    if (prev?.taskId && prev.taskId !== m.taskId) html += "</section>";
    html += divider(i);
    if (m.taskId && prev?.taskId !== m.taskId) html += `<section class="task-block" data-task="${escapeHtml(m.taskId)}">${taskHeadHtml(c, m.taskId)}`;
    html += messageHtml(m, c.messages[i + 1]);
  });
  if (c.messages[c.messages.length - 1]?.taskId) html += "</section>";
  // Cartes de sous-agents dépliées : elles le restent (même conversation seulement).
  const open = el.messages.dataset.conv === c.id ? detailsState(el.messages) : null;
  el.messages.innerHTML = `<div class="thread">${html}${divider(c.messages.length)}</div>`;
  el.messages.dataset.conv = c.id;
  if (open) restoreDetails(el.messages, open, false);
  markSelectedTask();
  scrollBottom();
}

/** Statut affiché d'une tâche : celui de son exécution si elle tourne, sinon celui enregistré. */
function taskStatus(c: Conversation, taskId: string): string {
  const run = runOfTask(c.id, taskId);
  if (run) return run.approvals.size ? "waiting" : run.queued ? "queued" : "running";
  const s: string = c.tasks?.find((x) => x.id === taskId)?.status ?? "done";
  // Exécution interrompue (application fermée) : jamais « en cours » sans exécution.
  if (s === "running" || s === "waiting") return "stopped";
  // Valeur lue sur le disque (sauvegarde importée…) : seules les valeurs connues passent.
  return s === "stopped" || s === "error" ? s : "done";
}

const TASK_STATUS_KEY: Record<string, string> = {
  running: "taskStatusRunning",
  waiting: "taskStatusWaiting",
  queued: "queuedWaiting",
  done: "taskStatusDone",
  stopped: "taskStatusStopped",
  error: "taskStatusError",
};

function taskHeadHtml(c: Conversation, taskId: string): string {
  const task = c.tasks?.find((x) => x.id === taskId);
  const status = taskStatus(c, taskId);
  const active = status === "running" || status === "waiting" || status === "queued";
  return `<div class="task-block-head" data-status="${status}" title="${escapeHtml(t("taskSelectTitle"))}">
    <span class="task-dot"></span>
    <span class="task-block-label">${escapeHtml(t("taskLabel"))}</span>
    <span class="task-block-title">${escapeHtml(task?.title ?? t("taskUntitled"))}</span>
    <span class="task-block-status">${escapeHtml(t(TASK_STATUS_KEY[status] ?? "taskStatusDone"))}</span>
    ${active ? `<button type="button" class="icon-btn sm" data-task-stop title="${escapeHtml(t("taskStop"))}" aria-label="${escapeHtml(t("taskStop"))}">${icons.stop}</button>` : ""}
  </div>`;
}

/** Met en évidence la tâche suivie (barre d'activité, Échap) dans le fil. */
function markSelectedTask() {
  const c = state.current;
  const sel = c ? runFor(c.id) : undefined;
  const multi = !!c && runsOf(c.id).length > 1;
  el.messages.querySelectorAll<HTMLElement>(".task-block").forEach((b) => b.classList.toggle("selected", multi && sel?.taskId === b.dataset.task));
}

/** Rafraîchit les en-têtes de tâches (statut, bouton d'arrêt) sans redessiner les messages. */
function refreshTaskHeads() {
  const c = state.current;
  if (!c) return;
  el.messages.querySelectorAll<HTMLElement>(".task-block").forEach((b) => {
    const head = b.querySelector<HTMLElement>(".task-block-head");
    const id = b.dataset.task!;
    if (head && head.dataset.status !== taskStatus(c, id)) head.outerHTML = taskHeadHtml(c, id);
  });
  markSelectedTask();
}
window.addEventListener("venice:runs", refreshTaskHeads);

/**
 * État ouvert/fermé des blocs repliables d'un nœud, pour le garder après un re-rendu : par clé
 * (`data-key`, cartes de sous-agents, dont le contenu varie) sinon par position.
 */
function detailsState(root: ParentNode) {
  const keyed = new Map<string, boolean>();
  const plain: boolean[] = [];
  root.querySelectorAll<HTMLDetailsElement>("details").forEach((d) => (d.dataset.key ? keyed.set(d.dataset.key, d.open) : plain.push(d.open)));
  return { keyed, plain };
}

function restoreDetails(root: ParentNode, { keyed, plain }: ReturnType<typeof detailsState>, byPosition = true) {
  let i = 0;
  root.querySelectorAll<HTMLDetailsElement>("details").forEach((d) => {
    const key = d.dataset.key;
    if (!key) {
      const v = plain[i++];
      if (byPosition && v !== undefined) d.open = v;
    } else if (keyed.has(key) && !d.hasAttribute("data-keep-open")) d.open = keyed.get(key)!;
  });
}

/** Re-rendu d'un seul message, limité à une fois par frame pendant le streaming. */
const dirty = new Set<Message>();
let rafPending = false;
export function rerenderMessage(m: Message, force = false) {
  dirty.add(m);
  const draw = () => {
    rafPending = false;
    const c = state.current;
    if (!c) return dirty.clear();
    const stick = nearBottom();
    for (const msg of dirty) {
      const node = el.messages.querySelector(`.msg[data-id="${CSS.escape(String(msg.id))}"]`);
      const idx = c.messages.indexOf(msg);
      if (idx < 0) continue;
      if (!node) {
        // Nouveau message (tour suivant de l'agent) : on l'ajoute au fil, juste après le
        // précédent (une tâche insère dans son bloc, pas forcément en fin de fil).
        const thread = el.messages.querySelector(".thread");
        const prev = c.messages[idx - 1];
        const prevNode = prev && el.messages.querySelector(`.msg[data-id="${CSS.escape(String(prev.id))}"]`);
        // Début d'un autre bloc (tâche) : rendu complet, pour l'en-tête.
        if (!thread || (prev && !prevNode) || (prev?.taskId ?? "") !== (msg.taskId ?? "")) {
          renderConversation();
          break;
        }
        if (prevNode) prevNode.insertAdjacentHTML("afterend", messageHtml(msg, c.messages[idx + 1]));
        else thread.insertAdjacentHTML("afterbegin", messageHtml(msg, c.messages[idx + 1]));
        // Le message précédent perd ses actions de fin de tour.
        if (prevNode) prevNode.outerHTML = messageHtml(prev, msg);
        continue;
      }
      const open = detailsState(node);
      node.outerHTML = messageHtml(msg, c.messages[idx + 1]);
      const fresh = el.messages.querySelector(`.msg[data-id="${CSS.escape(String(msg.id))}"]`);
      if (fresh) restoreDetails(fresh, open);
    }
    dirty.clear();
    if (stick) scrollBottom();
  };
  if (force) return draw();
  if (!rafPending) {
    rafPending = true;
    requestAnimationFrame(draw);
  }
}

el.messages.addEventListener("click", async (ev) => {
  const target = ev.target as HTMLElement;
  // Plusieurs tâches en cours : cliquer dans un bloc (ou dans le fil principal) le fait suivre.
  const conv = state.current;
  // Carte de sous-agent : c'est lui qui est visé (arrêt, approbations, sélection).
  const subId = target.closest<HTMLElement>("[data-subagent]")?.dataset.subagent;
  if (subId && conv && target.closest("[data-subagent-stop]")) {
    const run = runOfTask(conv.id, subId);
    if (run) stopRun(run);
    return;
  }
  if (conv && runsOf(conv.id).length > 1 && target.closest(".msg, .task-block-head")) {
    // (Un clic dans une carte de sous-agent suit son agent principal : Échap arrête tout l'ensemble,
    // le sous-agent seul s'arrête avec le bouton de sa carte.)
    const run = runOfTask(conv.id, target.closest<HTMLElement>(".task-block")?.dataset.task);
    if (run && run !== runFor(conv.id)) {
      state.selectedRun.set(conv.id, run.id);
      markSelectedTask();
      renderActivity();
      updateComposerState();
      runsChanged();
    }
  }
  if (target.closest("[data-task-stop]") && conv) {
    const run = runOfTask(conv.id, target.closest<HTMLElement>(".task-block")?.dataset.task);
    if (run) stopRun(run);
    return;
  }
  // Contenu Markdown (texte du modèle) : aucun attribut de contrôle n'y est honoré
  // (data-approve, data-act, data-ws…). Seul le bouton « Copier » des blocs de code,
  // injecté par l'application après désinfection, y est actif.
  const md = target.closest(".md");
  if (md) {
    const codeBtn = target.closest<HTMLElement>(".copy-code");
    if (codeBtn && md.contains(codeBtn)) {
      const code = codeBtn.closest(".code-block")?.querySelector("code")?.textContent ?? "";
      return copy(code, codeBtn);
    }
    return;
  }
  if (target.closest("[data-open-settings]")) return openSettings();
  if (target.closest("[data-pick-ws]")) return chooseWorkspace();
  if (target.closest("[data-ssh]")) return openSshDialog();
  if (target.closest("[data-edit-project]")) return openProjectDialog(findProject(opts().projectId));
  if (target.closest("[data-init-agents]")) {
    el.input.value = INIT_AGENTS_PROMPT();
    autoGrow(el.input);
    return el.input.focus();
  }
  const wsItem = target.closest<HTMLElement>("[data-ws]");
  if (wsItem) return selectWorkspace(wsItem.dataset.ws!);

  const approve = target.closest<HTMLElement>("[data-approve]");
  if (approve) {
    const id = approve.closest<HTMLElement>("[data-tc]")?.dataset.tc;
    // Approbation de l'exécution du bloc cliqué : deux tâches peuvent avoir le même identifiant
    // d'appel (fournisseurs qui numérotent call_0…), il ne faut pas résoudre celle de l'autre.
    const owner = state.current
      ? subId
        ? runOfTask(state.current.id, subId)
        : runOfTask(state.current.id, approve.closest<HTMLElement>(".task-block")?.dataset.task)
      : undefined;
    // (Sous-agent terminé : plus rien à résoudre, surtout pas l'appel homonyme d'une autre exécution.)
    const resolve = id && (owner ? owner.approvals.get(id) : subId ? undefined : state.approvals.get(id));
    if (resolve) resolve(approve.dataset.approve as "allow" | "always" | "deny");
    return;
  }

  const saveBtn = target.closest<HTMLElement>("[data-save-image]");
  if (saveBtn && state.current) {
    const m = state.current.messages.find((x) => x.id === saveBtn.closest<HTMLElement>(".msg")?.dataset.id);
    const src = m?.generated?.[Number(saveBtn.dataset.saveImage)];
    if (!m || !src) return;
    try {
      if (await api.saveImage(src, imageName(m))) toast(t("imageSaved"));
    } catch (e) {
      toast(String(e), true);
    }
    return;
  }
  const zoomImg = target.closest<HTMLImageElement>(".gen-image img, .msg-attachments img");
  if (zoomImg && state.current) {
    const m = state.current.messages.find((x) => x.id === zoomImg.closest<HTMLElement>(".msg")?.dataset.id);
    const transform = isVenice() ? (op: Parameters<typeof runTransform>[0], src: string, prompt?: string) => runTransform(op, src, prompt) : undefined;
    return openLightbox(zoomImg.src, m ? imageName(m) : "image", { transform });
  }

  const actBtn = target.closest<HTMLElement>("[data-act]");
  const msgEl = target.closest<HTMLElement>(".msg");
  if (!actBtn || !msgEl || !state.current) return;
  const msg = state.current.messages.find((m) => m.id === msgEl.dataset.id);
  if (!msg) return;

  switch (actBtn.dataset.act) {
    case "copy":
      return copy(turnText(msg), actBtn);
    case "retry":
      return regenerate(msg);
    case "keep-compare": {
      const c = msg.compare;
      if (!c || state.busy) return;
      msg.compare = { model: msg.model ?? "", content: msg.content, reasoning: msg.reasoning, usage: msg.usage };
      Object.assign(msg, { model: c.model, content: c.content, reasoning: c.reasoning, usage: c.usage, citations: undefined, error: undefined });
      rerenderMessage(msg, true);
      return saveCurrent();
    }
    case "media-save":
      if (!msg.media) return;
      try {
        if (await api.mediaExport(msg.media.id, imageName(msg), mediaExt(msg.media.mime))) toast(t("mediaSaved"));
      } catch (e) {
        toast(String(e), true);
      }
      return;
    case "branch-prev":
    case "branch-next": {
      if (state.busy) return;
      const idx = state.current.messages.indexOf(msg);
      switchBranch(state.current, idx, (msg.branch ?? 0) + (actBtn.dataset.act === "branch-next" ? 1 : -1));
      renderConversation();
      return saveCurrent();
    }
    case "seed":
      state.lockedSeed = msg.seed ?? null;
      if (!state.imageMode && state.current) {
        state.current.media = "image";
        fillTopModelSelect();
      }
      renderChrome();
      return toast(`${t("seedWord")} ${msg.seed} ${t("seedReused")}`);
    case "speak":
      return speak(msg.id, turnText(msg)).catch((e) => toast(`${t("speakUnavailable")} ${e instanceof Error ? e.message : String(e)}`, true));
    case "edit":
      return editMessage(msg, msgEl);
  }
});

/** Retouche (agrandissement…) : le résultat ne se régénère pas comme une image. */
function isImageOp(m: Message): boolean {
  const msgs = state.current?.messages ?? [];
  return !!msgs[msgs.indexOf(m) - 1]?.imageOp;
}

/** Nom de fichier d'une image générée : début de la description qui l'a produite. */
function imageName(m: Message): string {
  const msgs = state.current?.messages ?? [];
  const prompt = msgs[msgs.indexOf(m) - 1]?.content ?? "image";
  return prompt.replace(/[^\p{L}\p{N} _-]+/gu, " ").trim().slice(0, 50).replace(/\s+/g, "-") || "image";
}

/** Texte d'un tour complet de l'agent (plusieurs messages assistant consécutifs). */
function turnText(msg: Message): string {
  if (msg.role === "user" || !state.current) return msg.content;
  const msgs = state.current.messages;
  let i = msgs.indexOf(msg);
  const parts: string[] = [];
  while (i >= 0 && msgs[i].role === "assistant") parts.unshift(msgs[i--].content);
  return parts.filter((p) => p.trim()).join("\n\n");
}

function editMessage(msg: Message, node: HTMLElement) {
  if (state.busy) return;
  const bubble = node.querySelector<HTMLElement>(".bubble")!;
  const box = document.createElement("div");
  box.className = "edit-box";
  box.innerHTML = `<textarea rows="3"></textarea>
    <div class="row end"><button class="btn-ghost" data-edit="cancel">${t("cancel")}</button>
    <button class="btn-primary" data-edit="send">${t("send")}</button></div>`;
  const ta = box.querySelector("textarea")!;
  ta.value = msg.content;
  bubble.replaceWith(box);
  node.querySelector(".msg-actions")?.remove();
  ta.focus();
  autoGrow(ta);
  ta.addEventListener("input", () => autoGrow(ta));
  box.addEventListener("click", async (e) => {
    const action = (e.target as HTMLElement).dataset.edit;
    if (action === "cancel") renderConversation();
    if (action === "send") {
      const text = ta.value.trim();
      if (!text || !state.current) return;
      const idx = state.current.messages.findIndex((m) => m.id === msg.id);
      // L'ancienne version et sa suite restent consultables (‹ 1/2 ›).
      fork(state.current, idx);
      msg.content = text;
      state.current.messages = state.current.messages.slice(0, idx + 1);
      await runTurn();
    }
  });
}

async function regenerate(msg: Message) {
  if (state.busy || !state.current) return;
  const msgs = state.current.messages;
  let idx = msgs.indexOf(msg);
  // On repart du dernier message utilisateur précédant ce tour.
  while (idx >= 0 && msgs[idx].role !== "user") idx--;
  if (idx < 0) return;
  fork(state.current, idx);
  state.current.messages = state.current.messages.slice(0, idx + 1);
  renderConversation();
  await (msg.generated?.length ? runImage() : msg.media ? runQueued(msg.media.kind === "video" ? "video" : "music") : runAgent());
}

// Bouton lecture/arrêt à jour quand la lecture commence ou se termine.
initSpeech(() => {
  const c = state.current;
  if (!c) return;
  for (const m of c.messages) if (m.role === "assistant" && m.content) rerenderMessage(m);
});
