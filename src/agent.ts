// Logique « agent » indépendante du DOM : invites système, conversion vers l'API,
// politique d'approbation et rendu des cartes d'outils.
import type { ApiMessage, Conversation, InstructionFile, Project, Risk, Settings, ToolCallRec, ToolDef } from "./api";
import { escapeHtml } from "./markdown";
import { locale, t } from "./i18n";

const today = () => new Date().toLocaleDateString(locale(), { weekday: "long", day: "numeric", month: "long", year: "numeric" });

export interface Platform {
  os: string;
  shell: string;
  shellGuidance?: string;
  /** Serveur SSH du dossier de projet, le cas échéant. */
  remote?: string;
}

export function codeSystemPrompt(workspace: string, p: Platform): string {
  return `You are an expert software engineering agent working directly in the user's project.
Project root: ${workspace}${p.remote ? ` — on the REMOTE server ${p.remote} (all tools operate on that server over SSH, not on the user's computer)` : ""}
Operating system: ${p.os}. Today: ${today()}.
Shell used by run_command: ${p.shell}. ${p.shellGuidance ?? ""}

How to work:
- Explore before changing anything: use list_files, search_files and read_file. Never guess file contents.
- Make focused, minimal changes with edit_file. old_string must be copied exactly from read_file output, WITHOUT the line-number prefix. Use write_file only for new files or complete rewrites.
- Follow the project's existing style, conventions and libraries.
- After modifying code, run the relevant build, linter or tests with run_command when the project has them, and fix what fails.
- Commands are non-interactive and time-limited: never start servers, watchers or REPLs; pass flags such as --yes when needed.
- Never run destructive commands (rm -rf, git reset --hard, git push --force, dropping databases, restarting services…) unless the user explicitly asked for it.
- Use git_status, git_diff and git_log to inspect version control; commit or push only when the user asks.
- If the user refuses an action, stop and ask how to proceed instead of trying a workaround.
- Work autonomously until the task is fully done. Never end your turn by announcing what you are about to do ("I will now…", "Je vais…"): call the tool directly in the same turn. Only end your turn when the task is complete or when you genuinely need the user's input.
- Be concise. When finished, summarize what you changed and how you verified it.
- Always answer in the user's language (English by default).`;
}

const WEB_PROMPT = (native: boolean) =>
  (native
    ? t("webPromptNative")
    : t("webPromptTools")) + ` ${t("webPromptCite")} ${t("webPromptDate")} ${today()}.`;

const SYSTEM_ACCESS_PROMPT = `System access is enabled for this session: list_files, read_file, search_files, write_file and edit_file also accept ABSOLUTE paths outside the project root (e.g. /etc/fail2ban/jail.local), on the same machine as the project. The user approves every change outside the project.
- Read a system file before changing it and keep the existing format and comments.
- Prefer drop-in/override files when the software supports them (e.g. jail.local, conf.d/, *.d/ directories) rather than editing package-managed defaults.
- After changing a service configuration, validate it if a check command exists (nginx -t, sshd -t, fail2ban-client -t, visudo -c…) and tell the user how to reload the service instead of restarting it yourself, unless asked.
- Writing root-owned files requires the connected user to have write permission (e.g. connected as root); if access is denied, explain it to the user.`;

/** Contexte additionnel : consignes du dossier (AGENTS.md…) et projet de la conversation. */
export interface PromptExtras {
  instructions?: InstructionFile[];
  project?: Project | null;
  /** Fichiers de référence préparés (extraits pertinents pour les gros projets). */
  projectFiles?: string;
  /** Recherche web intégrée à l'API (pas d'outil web_search). */
  nativeSearch?: boolean;
}

export function instructionsPrompt(files: InstructionFile[]): string {
  if (!files.length) return "";
  const body = files.map((f) => `<instructions file="${f.name}">\n${f.content}\n</instructions>`).join("\n\n");
  return `Project instructions, loaded automatically from the project root. Follow them: they take precedence over your defaults (but not over the user's explicit requests). Sub-directories may contain their own AGENTS.md: read it before working there.\n\n${body}`;
}

/**
 * `files` : contenu des fichiers de référence préparé côté Rust (en entier, ou extraits pertinents
 * pour les gros projets). À défaut, les fichiers sont joints en entier.
 */
export function projectPrompt(p: Project, files?: string): string {
  const parts = [t("projectPromptIntro", { name: p.name })];
  if (p.instructions.trim()) parts.push(`${t("projectPromptInstructions")}\n${p.instructions.trim()}`);
  if (p.files.length) {
    parts.push(
      `${t("projectPromptFiles")}\n\n` +
        (files ?? p.files.map((f) => `<fichier nom="${f.name}">\n${f.text}\n</fichier>`).join("\n\n")),
    );
  }
  return parts.join("\n\n");
}

/** Instructions de l'utilisateur : celles enregistrées (à jour), sinon le texte gardé dans la conversation. */
export function promptText(conv: Pick<Conversation, "promptId" | "systemPrompt">, settings: Settings): string {
  const preset = conv.promptId ? settings.systemPrompts?.find((p) => p.id === conv.promptId) : undefined;
  return preset?.text ?? conv.systemPrompt ?? "";
}

export function systemPrompt(conv: Conversation, settings: Settings, platform: Platform, extras: PromptExtras = {}): string {
  const parts: string[] = [];
  if (conv.kind === "code" && conv.workspace) {
    parts.push(codeSystemPrompt(conv.workspace, platform));
    const instr = instructionsPrompt(extras.instructions ?? []);
    if (instr) parts.push(instr);
    if (conv.systemAccess) parts.push(SYSTEM_ACCESS_PROMPT);
  }
  if (extras.project) parts.push(projectPrompt(extras.project, extras.projectFiles));
  // Un personnage Venice remplace les instructions de l'utilisateur.
  const user = conv.kind === "chat" && conv.character ? "" : promptText(conv, settings).trim();
  if (user) parts.push(user);
  if (conv.webSearch) parts.push(WEB_PROMPT(!!extras.nativeSearch));
  return parts.join("\n\n");
}

export const INIT_AGENTS_PROMPT = () => t("initAgentsPrompt");

// ---------------------------------------------------------------- délégation (sous-agents)

/** Outil de délégation, géré par l'application (jamais envoyé au backend). */
export const DELEGATE_TOOL = "delegate";
/** Sous-agents au plus par tour de l'agent principal (au-delà : erreur renvoyée au modèle). */
export const MAX_SUBAGENTS = 6;

/** Définition de l'outil `delegate`, proposé à l'agent principal en mode Code. */
export function delegateToolDef(): ToolDef {
  return {
    risk: "read",
    definition: {
      type: "function",
      function: {
        name: DELEGATE_TOOL,
        description: `Delegate a self-contained piece of work to a sub-agent that works in this project with the same tools as you (its actions follow the same approval rules). Call this tool several times in the same turn to run up to ${MAX_SUBAGENTS} sub-agents in parallel: you wait until all of them are finished and receive each one's final report as the tool result.
Use it for independent parts of a larger task: exploring separate areas of the code, independent changes to different files, research. Do simple or tightly coupled work yourself.
A sub-agent starts with no memory of this conversation, so the prompt must be a complete brief: the goal, the relevant files and context, constraints, and what to report back. Never give two sub-agents the same files to change. Sub-agents cannot delegate further. After the reports arrive, check and combine them for the user.`,
        parameters: {
          type: "object",
          properties: {
            description: { type: "string", description: "Short title of the task (3 to 6 words), shown to the user." },
            prompt: { type: "string", description: "Complete, self-contained brief for the sub-agent." },
          },
          required: ["description", "prompt"],
        },
      },
    },
  };
}

/** Ajouté à l'invite système d'un sous-agent. */
export const SUBAGENT_PROMPT = `You are a sub-agent. A lead agent delegated the task in the first user message to you: that message is your complete brief. Nobody can answer questions while you work, so work autonomously with your tools and make reasonable assumptions when something is unclear (mention them in your report). Stay within the scope of the brief. Other agents may be changing files in this project at the same time: read a file right before you edit it.
When you are done, end your turn with a final report: what you did and found, the files you changed, how you verified it, and anything left undone. The report is the only part of your work the lead agent sees, so make it complete but concise.`;

/** Au-delà de ces derniers tours d'outils, les anciens résultats sont tronqués dans les requêtes. */
const KEEP_FULL_TOOL_TURNS = 8;
const OLD_RESULT_CHARS = 1500;

export const COMPACT_PROMPT = () => t("compactPrompt");

export function toApiMessages(conv: Conversation, system: string): ApiMessage[] {
  const out: ApiMessage[] = [];
  if (system) out.push({ role: "system", content: system });
  const start = conv.compaction ? Math.min(conv.compaction.upto, conv.messages.length) : 0;
  let pendingSummary = conv.compaction
    ? `[${t("compactedContextLabel")}]\n\n${conv.compaction.summary}`
    : "";
  const msgs = conv.messages.slice(start);
  // Indice du premier tour d'outils dont les résultats restent complets.
  const toolTurns = msgs.map((m, i) => (m.toolCalls?.length ? i : -1)).filter((i) => i >= 0);
  const keepFrom = toolTurns.length > KEEP_FULL_TOOL_TURNS ? toolTurns[toolTurns.length - KEEP_FULL_TOOL_TURNS] : 0;
  if (pendingSummary && msgs[0]?.role !== "user") {
    // Compaction en cours de tâche : le résumé tient lieu de dernière consigne.
    out.push({ role: "user", content: `${pendingSummary}\n\n${t("resumeTask")}` });
    pendingSummary = "";
  }
  for (const [idx, m] of msgs.entries()) {
    if (m.role === "user") {
      // Certaines API refusent un message « user » juste après des résultats d'outils.
      if (out.length && out[out.length - 1].role === "tool") {
        out.push({ role: "assistant", content: t("histInterrupted") });
      }
      let content = m.content;
      for (const f of m.files ?? []) content += `\n\n<fichier nom="${f.name}">\n${f.text}\n</fichier>`;
      if (pendingSummary) {
        content = `${pendingSummary}\n\n---\n\n${content}`;
        pendingSummary = "";
      }
      out.push({ role: "user", content, images: m.imageOp ? [] : (m.images ?? []) });
      continue;
    }
    const calls = m.toolCalls ?? [];
    if (m.generated?.length || m.media) {
      // Image, vidéo ou audio générés : le modèle de texte sait seulement qu'ils existent.
      const what = t(m.media?.kind === "video" ? "videoGenerated" : m.media ? "audioGenerated" : "imageGenerated");
      out.push({ role: "assistant", content: t("histGenerated", { what, model: m.model ?? t("histSomeModel") }) });
    } else if (calls.length) {
      out.push({
        role: "assistant",
        content: m.content,
        toolCalls: calls.map(({ id, name, arguments: a }) => ({ id, name, arguments: a })),
      });
      for (const c of calls) {
        let content = c.result ?? t("histNotRun");
        if (idx < keepFrom && content.length > OLD_RESULT_CHARS) {
          content = `${content.slice(0, OLD_RESULT_CHARS)}\n${t("histTruncated")}`;
        }
        out.push({ role: "tool", toolCallId: c.id, name: c.name, content });
      }
    } else if (m.content.trim()) {
      out.push({ role: "assistant", content: m.content });
    }
  }
  return out;
}

// L'approbation des appels est décidée par le backend (`needs_approval`, src-tauri/src/tools.rs),
// qui la revérifie à l'exécution.

// ---------------------------------------------------------------- rendu

const parse = (s: string): Record<string, unknown> => {
  try {
    const v = JSON.parse(s || "{}");
    return v && typeof v === "object" ? v : {};
  } catch {
    return {};
  }
};

const str = (v: unknown) => (typeof v === "string" ? v : v == null ? "" : JSON.stringify(v));
const code = (s: string, max = 120) => `<code>${escapeHtml(s.length > max ? s.slice(0, max) + "…" : s)}</code>`;

const ICONS: Record<string, string> = {
  search: '<svg viewBox="0 0 24 24"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/></svg>',
  globe: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/></svg>',
  file: '<svg viewBox="0 0 24 24"><path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><path d="M14 3v6h6"/></svg>',
  folder: '<svg viewBox="0 0 24 24"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>',
  edit: '<svg viewBox="0 0 24 24"><path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/></svg>',
  term: '<svg viewBox="0 0 24 24"><path d="m4 17 6-5-6-5M12 19h8"/></svg>',
  plug: '<svg viewBox="0 0 24 24"><path d="M9 2v6M15 2v6M6 8h12v4a6 6 0 0 1-12 0zM12 18v4"/></svg>',
  note: '<svg viewBox="0 0 24 24"><path d="M5 4h14v12l-4 4H5z"/><path d="M15 20v-4h4M8 9h8M8 13h5"/></svg>',
  agent: '<svg viewBox="0 0 24 24"><circle cx="12" cy="5" r="2.5"/><circle cx="5" cy="19" r="2.5"/><circle cx="19" cy="19" r="2.5"/><path d="M12 7.5v4M12 11.5 6.5 17M12 11.5l5.5 5.5"/></svg>',
};

/** Icône d'un sous-agent (carte dans le fil). */
export const AGENT_ICON = ICONS.agent;

/** L'agent s'arrête-t-il en annonçant une action au lieu de l'exécuter ? */
export function looksUnfinished(text: string): boolean {
  const tail = text.trim().slice(-400);
  if (!tail || tail.endsWith("?")) return false;
  if (tail.endsWith(":")) return true;
  const lastPara = tail.split(/\n\s*\n/).pop() ?? tail;
  return /\b(je vais|je m'en occupe|laisse[- ]moi|commençons|procédons|passons (maintenant )?à|let me|i'll|i will|now i|next,? i|let's)\b/i.test(lastPara);
}

/** Libellé texte (sans HTML) d'un appel d'outil, pour la barre d'activité. */
export function toolLabel(tc: ToolCallRec): string {
  const div = document.createElement("div");
  div.innerHTML = toolTitle(tc).html;
  return div.textContent ?? tc.name;
}

export function toolTitle(tc: ToolCallRec): { icon: string; html: string } {
  const a = parse(tc.arguments);
  switch (tc.name) {
    case "web_search":
      return { icon: ICONS.search, html: `${t("webSearchTool")} ${code(str(a.query))}` };
    case "fetch_url":
      return { icon: ICONS.globe, html: `${t("readPage")} ${code(str(a.url))}` };
    case "list_files":
      return { icon: ICONS.folder, html: `${t("listFiles")} ${code(str(a.path) || ".")}` };
    case "read_file":
      return { icon: ICONS.file, html: `${t("readFile")} ${code(str(a.path))}` };
    case "search_files":
      return { icon: ICONS.search, html: `${t("searchFiles")} ${code(str(a.pattern))}${a.glob ? ` ${t("inGlob")} ${code(str(a.glob))}` : ""}` };
    case "write_file":
      return { icon: ICONS.edit, html: `${t("writeFile")} ${code(str(a.path))}` };
    case "edit_file":
      return { icon: ICONS.edit, html: `${t("editFile")} ${code(str(a.path))}` };
    case "run_command":
      return { icon: ICONS.term, html: code(`$ ${str(a.command)}`, 200) };
    // (Nom en clair : bulletin.ts dépend de state.ts, qui dépend de ce module.)
    case "post_note":
      return { icon: ICONS.note, html: `${t("noteTool")} ${escapeHtml(str(a.note).slice(0, 160))}` };
    case DELEGATE_TOOL:
      return { icon: ICONS.agent, html: `${t("delegateTool")} ${escapeHtml(str(a.description) || t("taskUntitled"))}` };
    default: {
      const label = tc.name.replace(/^mcp_/, "").replace(/_/, " › ");
      return { icon: ICONS.plug, html: `MCP ${code(label)}` };
    }
  }
}

export function diffHtml(diff: string): string {
  const lines = diff.split("\n").map((l) => {
    const cls = l.startsWith("+++") || l.startsWith("---") ? "meta" : l.startsWith("+") ? "add" : l.startsWith("-") ? "del" : l.startsWith("@@") ? "hunk" : "";
    return `<span class="${cls}">${escapeHtml(l) || " "}</span>`;
  });
  return `<pre class="diff">${lines.join("\n")}</pre>`;
}

const STATUS_LABEL = (): Record<ToolCallRec["status"], string> => ({
  queued: "",
  pending: t("awaitingApproval"),
  running: t("runningWord"),
  done: "",
  error: t("errorWord"),
  denied: t("deniedWord"),
});

/**
 * Commande qui peut masquer une partie de son contenu à l'approbation : très longue, sur
 * plusieurs lignes, avec de longues suites d'espaces (`git status<300 espaces>; curl …|sh`)
 * ou des caractères invisibles / de contrôle bidirectionnel.
 */
function suspiciousCommand(cmd: string): boolean {
  if (cmd.length > 200 || /[\r\n]/.test(cmd) || /\s{8,}/.test(cmd)) return true;
  // Espaces de largeur nulle, marques et contrôles bidirectionnels (dont la marque de lettre arabe
  // U+061C), BOM, trait d'union conditionnel (U+00AD), remplissages hangul invisibles et caractères
  // de contrôle C0 (hors tabulation, CR et LF) ou DEL, qui peuvent effacer ou réécrire l'affichage.
  return [...cmd].some((c) => {
    const n = c.codePointAt(0) ?? 0;
    return (
      (n < 0x20 && n !== 0x09 && n !== 0x0a && n !== 0x0d) ||
      n === 0x7f ||
      n === 0x00ad ||
      n === 0x061c ||
      n === 0x115f ||
      n === 0x1160 ||
      n === 0x3164 ||
      n === 0xffa0 ||
      (n >= 0x200b && n <= 0x200f) ||
      (n >= 0x202a && n <= 0x202e) ||
      (n >= 0x2060 && n <= 0x2069) ||
      n === 0xfeff
    );
  });
}

export function toolCardHtml(tc: ToolCallRec, risk: Risk | undefined): string {
  const { icon, html } = toolTitle(tc);
  const args = parse(tc.arguments);
  const showArgs = tc.name.startsWith("mcp_") || !["read_file", "list_files", "run_command"].includes(tc.name);
  const argsBlock =
    showArgs && Object.keys(args).length && tc.name !== "write_file" && tc.name !== "edit_file"
      ? `<div class="tool-label">${t("argsWord")}</div><pre>${escapeHtml(JSON.stringify(args, null, 2))}</pre>`
      : "";
  const result = tc.result ? `<div class="tool-label">${t("resultWord")}</div><pre>${escapeHtml(tc.result.length > 20000 ? tc.result.slice(0, 20000) + "\n…" : tc.result)}</pre>` : "";
  const details = argsBlock || result ? `<details${tc.status === "error" ? " open" : ""}><summary>${t("detailsWord")}</summary>${argsBlock}${result}</details>` : "";
  const diff = tc.diff ? diffHtml(tc.diff) : "";
  let approval = "";
  let fullValue = "";
  if (tc.status === "pending") {
    // Approbation : la commande, l'URL ou la requête de recherche complète, jamais tronquée
    // (le titre, lui, l'est).
    const value =
      tc.name === "run_command" ? str(args.command) : tc.name === "fetch_url" ? str(args.url) : tc.name === "web_search" ? str(args.query) : "";
    if (value) {
      const warn = tc.name === "run_command" && suspiciousCommand(value) ? `<div class="tool-warn">${t("commandSuspicious")}</div>` : "";
      fullValue = `<div class="tool-full">${warn}<pre class="tool-cmd">${escapeHtml(value)}</pre></div>`;
    }
    const always =
      risk === "mcp"
        ? `<button class="btn-ghost sm" data-approve="always">${t("alwaysAllowTool")}</button>`
        : risk === "write" && !tc.outside
          ? `<button class="btn-ghost sm" data-approve="always">${t("acceptAllEdits")}</button>`
          : "";
    const question = tc.outside
      ? `${risk === "write" ? t("modifyWord") : t("readWord")} <strong>${t("outsideProject")}</strong> : ${code(tc.outside, 200)} ?`
      : risk === "exec"
        ? t("approveExec")
        : risk === "write"
          ? t("approveWrite")
          : risk === "net"
            ? tc.name === "web_search" ? t("approveSearch") : t("approveNet")
            : t("approveCall");
    approval = `<div class="tool-approve${tc.outside ? " outside" : ""}">
      <span>${question}</span>
      <span class="row">
        <button class="btn-ghost sm danger" data-approve="deny">${t("refuse")}</button>
        ${always}
        <button class="btn-primary sm" data-approve="allow">${t("allow")}</button>
      </span>
    </div>`;
  }
  const spinner = tc.status === "running" ? '<span class="spinner"></span>' : "";
  return `<div class="tool ${tc.status}" data-tc="${escapeHtml(tc.id)}">
    <div class="tool-head">${icon}<span class="tool-title">${html}</span>${tc.outside ? `<span class="badge-outside" title="${t("outsideProjectBadge")}">${t("outsideProject")}</span>` : ""}${spinner}<span class="tool-status">${STATUS_LABEL()[tc.status]}</span></div>
    ${diff}${fullValue}${details}${approval}
  </div>`;
}
