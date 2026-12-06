// État partagé de l'interface : éléments du DOM, conversation ouverte, brouillon et options effectives.
import type { ConversationSummary, Conversation, InstructionFile, Kind, McpServerStatus, MediaMode, Message, ModelInfo, PermissionMode, ProjectContext, Risk, Settings, SubagentRec, Task, TextFile, ToolContext, UpdateInfo } from "./api";
import { systemPrompt, type Platform } from "./agent";
import { parseRemote } from "./ssh-ui";
import { findProject, projectChars } from "./projects-ui";
import { autoModel } from "./ui";
import { t } from "./i18n";

export const $ = <T extends HTMLElement = HTMLElement>(sel: string) => document.querySelector(sel) as T;

export const el = {
  app: $("#app"),
  convList: $("#conv-list"),
  search: $<HTMLInputElement>("#search"),
  newChatLabel: $("#new-chat-label"),
  title: $("#conv-title"),
  wsChip: $<HTMLButtonElement>("#ws-chip"),
  permSelect: $<HTMLSelectElement>("#perm-select"),
  modelSelect: $<HTMLSelectElement>("#model-select"),
  exportBtn: $<HTMLButtonElement>("#export-btn"),
  messages: $("#messages"),
  composer: $<HTMLFormElement>("#composer"),
  input: $<HTMLTextAreaElement>("#input"),
  attachments: $("#attachments"),
  fileInput: $<HTMLInputElement>("#file-input"),
  webToggle: $<HTMLButtonElement>("#web-toggle"),
  imgToggle: $<HTMLButtonElement>("#img-toggle"),
  vidToggle: $<HTMLButtonElement>("#vid-toggle"),
  musicToggle: $<HTMLButtonElement>("#music-toggle"),
  mediaOpts: $("#media-opts"),
  voiceBtn: $<HTMLButtonElement>("#voice-btn"),
  imgAspect: $<HTMLSelectElement>("#img-aspect"),
  imgVariants: $<HTMLSelectElement>("#img-variants"),
  seedChip: $<HTMLButtonElement>("#seed-chip"),
  mcpToggle: $<HTMLButtonElement>("#mcp-toggle"),
  sysToggle: $<HTMLButtonElement>("#sys-toggle"),
  sendBtn: $<HTMLButtonElement>("#send-btn"),
  hint: $("#hint"),
  drop: $("#drop-overlay"),
  toast: $("#toast"),
  settings: $<HTMLDialogElement>("#settings"),
  activity: $("#activity"),
  ctxMeter: $<HTMLButtonElement>("#ctx-meter"),
  usageInfo: $("#usage-info"),
  updateBanner: $("#update-banner"),
  gitBtn: $<HTMLButtonElement>("#git-btn"),
  wsPicker: $<HTMLButtonElement>("#ws-picker"),
  wsMenu: $("#ws-menu"),
  instrChip: $<HTMLButtonElement>("#instr-chip"),
  projectSelect: $<HTMLSelectElement>("#project-select"),
  projectEdit: $<HTMLButtonElement>("#project-edit"),
  convProject: $<HTMLSelectElement>("#conv-project"),
  promptSelect: $<HTMLSelectElement>("#prompt-select"),
  effortSelect: $<HTMLSelectElement>("#effort-select"),
  compareSelect: $<HTMLSelectElement>("#compare-select"),
  slashMenu: $("#slash-menu"),
};

/** Ce que fait l'agent en ce moment (barre d'activité). */
export interface Activity {
  phase: string;
  detail?: string;
  /** Début de la phase en cours. */
  since: number;
  /** Fin d'attente (nouvel essai), pour le compte à rebours. */
  until?: number;
  runStart: number;
  step: number;
  maxSteps: number;
}

/** Bilan du dernier tour de l'agent, affiché tant que rien d'autre ne se passe. */
export interface RunOutcome {
  convId: string;
  /** Tâche de l'exécution terminée : « Continuer » la relance (et non le fil principal). */
  taskId?: string;
  kind: "done" | "stopped" | "error" | "limit" | "denied" | "truncated";
  /** Recalculé à chaque affichage : suit la langue de l'interface. */
  text: () => string;
  canContinue: boolean;
}

/** Brouillon de la prochaine conversation (avant le premier envoi). */
export interface Draft {
  workspace?: string;
  webSearch: boolean;
  mcp: boolean;
  permissionMode: PermissionMode;
  systemAccess?: boolean;
  imageGen?: boolean;
  projectId?: string;
  /** Instructions enregistrées ("" = aucune). */
  promptId?: string;
  reasoningEffort?: string;
  character?: { slug: string; name: string };
  compareModel?: string;
  media?: MediaMode | "";
}

/** L'état d'une exécution en cours, détaché de la conversation affichée. */
export interface RunState {
  id: string;
  convId: string;
  taskId?: string;
  startedAt: number;
  busy: { requestId: string; msgId: string; stopped: boolean; extra?: string[] } | null;
  activity: Activity | null;
  /** Décisions d'approbation en attente, propres à ce run. */
  approvals: Map<string, (d: "allow" | "always" | "deny") => void>;
  lastRun: RunOutcome | null;
  /** En file d'attente : le nombre maximal d'exécutions simultanées est atteint. */
  queued?: boolean;
  /** Modèle figé au démarrage (une tâche lancée ensuite avec un autre modèle ne le change pas). */
  model: string;
  /** Exécution interne (compaction manuelle) : ne transforme pas l'envoi suivant en tâche. */
  internal?: boolean;
  /** Messages produits par cette exécution (question de départ comprise). */
  own: Set<string>;
  /**
   * Contexte figé au démarrage : messages visibles par cette exécution, hors ceux des autres
   * exécutions alors en cours (une tâche ne voit pas le travail inachevé des autres).
   */
  context: Set<string>;
  /**
   * Sous-agent lancé par l'outil `delegate` : son agent principal, le message qui porte l'appel
   * (redessiné à chaque changement) et l'enregistrement où vit son déroulé. `taskId` = `rec.id`.
   */
  sub?: { parent: RunState; host: Message; rec: SubagentRec };
}

/** Décision d'approbation d'un outil, en attente de choix dans une carte. */
export type ApprovalResolve = (d: "allow" | "always" | "deny") => void;

export const uid = () => crypto.randomUUID();

/** Approbations vides : renvoyées quand aucune conversation n'est affichée. */
const EMPTY_APPROVALS = new Map<string, ApprovalResolve>();

/** Exécutions actives d'une conversation (plusieurs tâches possibles), les plus anciennes d'abord. */
export const runsOf = (convId: string): RunState[] =>
  [...state.runs.values()].filter((r) => r.convId === convId && r.busy).sort((a, b) => a.startedAt - b.startedAt);

/**
 * Exécution « sélectionnée » d'une conversation : celle choisie dans le fil (bloc de tâche),
 * sinon la plus récente. C'est elle que suivent la barre d'activité, Échap et le bouton d'arrêt.
 */
export const runFor = (convId: string): RunState | undefined => {
  const runs = runsOf(convId);
  const sel = state.selectedRun.get(convId);
  // Par défaut, un agent principal plutôt qu'un de ses sous-agents.
  return runs.find((r) => r.id === sel) ?? runs.filter((r) => !r.sub).pop() ?? runs[runs.length - 1];
};

/** Exécution d'une tâche précise (undefined = fil principal), si elle tourne. */
export const runOfTask = (convId: string, taskId?: string) => runsOf(convId).find((r) => r.taskId === taskId);

/** Enregistre une nouvelle exécution (retirée de `state.runs` à la fin). */
export const newRun = (convId: string, taskId?: string): RunState => {
  const r: RunState = {
    id: uid(),
    convId,
    ...(taskId ? { taskId } : {}),
    startedAt: Date.now(),
    busy: null,
    activity: null,
    approvals: new Map(),
    lastRun: null,
    model: "",
    own: new Set(),
    context: new Set(),
  };
  state.runs.set(r.id, r);
  return r;
};

/** Exécutions actives (en cours ou en file d'attente), toutes conversations confondues. */
export const activeRuns = (): RunState[] => [...state.runs.values()].filter((r) => r.busy);

/** Conversation d'une exécution : l'objet vivant (modifié par la boucle), sinon celui affiché. */
export const convOf = (id: string): Conversation | undefined =>
  state.live.get(id) ?? (state.current?.id === id ? state.current : undefined);

/** Vrai si la conversation est celle affichée (rendu du fil, barre d'activité, compteur). */
export const shown = (conv: Conversation) => state.current === conv;

export const state = {
  settings: null as unknown as Settings,
  platform: { os: "linux", shell: "sh", shellPath: "", shellGuidance: "", version: "", venice: true, nativeSearch: true },
  keyConfigured: false,
  models: [] as ModelInfo[],
  imageModels: [] as ModelInfo[],
  /** Modèles de retouche d'image par un texte. */
  editModels: [] as ModelInfo[],
  videoModels: [] as ModelInfo[],
  musicModels: [] as ModelInfo[],
  selectedVideoModel: "",
  selectedMusicModel: "",
  /** Options de la prochaine vidéo / musique (durée, format, résolution, son, instrumental). */
  mediaOpts: { duration: "", aspect: "", resolution: "", audio: true, instrumental: false },
  convs: [] as ConversationSummary[],
  workspaces: [] as string[],
  mcp: [] as McpServerStatus[],
  mode: "chat" as Kind,
  current: null as Conversation | null,
  draft: { webSearch: false, mcp: true, permissionMode: "ask" } as Draft,
  pending: { images: [] as string[], files: [] as TextFile[] },
  selectedModel: "",
  selectedImageModel: "",
  imageAspect: "",
  /** Images par génération (0 = réglage par défaut). */
  imageVariants: 0,
  /** Graine imposée aux prochaines générations (null = au hasard). */
  lockedSeed: null as number | null,
  /** Création active (image, vidéo, musique) pour la conversation ou le brouillon (mode Chat). */
  get mediaMode(): MediaMode | undefined {
    const o = opts();
    return o.kind === "chat" ? o.media : undefined;
  },
  get imageMode(): boolean {
    return this.mediaMode === "image";
  },
  risks: new Map<string, Risk>(),
  /**
   * Exécutions en cours par conversation. L'état partagé reste accessible via les accesseurs
   * `busy`/`approvals`/`activity`/`lastRun` (liés à la conversation affichée), mais chaque
   * conversation a son propre run, ce qui permet à plusieurs agents de tourner en parallèle.
   */
  runs: new Map<string, RunState>(),
  /** Exécution choisie dans chaque conversation (id de run), cf. `runFor`. */
  selectedRun: new Map<string, string>(),
  /** Bilan de la dernière exécution terminée, par conversation. */
  lastRuns: new Map<string, RunOutcome>(),
  /**
   * Conversations dont une exécution est en cours : l'objet en mémoire fait foi (la boucle le
   * modifie et l'enregistre), il est réutilisé quand on rouvre la conversation au lieu d'une
   * copie relue sur le disque, ce qui permet de changer de conversation pendant la génération.
   */
  live: new Map<string, Conversation>(),
  // Accesseurs en lecture seule, liés à la conversation affichée : les exécutions écrivent
  // directement dans leur `RunState`.
  get busy() {
    return state.current ? runFor(state.current.id)?.busy ?? null : null;
  },
  /** Approbations en attente de toutes les tâches de la conversation affichée (cartes du fil). */
  get approvals(): ReadonlyMap<string, ApprovalResolve> {
    const runs = state.current ? runsOf(state.current.id) : [];
    return runs.length === 1 ? runs[0].approvals : runs.length ? new Map(runs.flatMap((r) => [...r.approvals])) : EMPTY_APPROVALS;
  },
  get activity() {
    return state.current ? runFor(state.current.id)?.activity ?? null : null;
  },
  get lastRun() {
    return state.current ? state.lastRuns.get(state.current.id) ?? null : null;
  },
  update: null as UpdateInfo | null,
  /** Projet affiché dans la barre latérale ("" = toutes les conversations). */
  projectFilter: "",
  /** Fichiers de consignes (AGENTS.md…) par dossier de projet. */
  instructions: new Map<string, InstructionFile[]>(),
  /** Recherche plein texte : requête et résultats (id → extrait). */
  search: { query: "", hits: new Map<string, string | null>() },
  /** Fichiers de référence préparés pour la dernière question, par conversation. */
  projectCtx: new Map<string, ProjectContext>(),
};

/** Plateforme vue par l'agent : la machine locale, ou le serveur SSH du dossier de projet. */
function platformFor(conv: Conversation): Platform {
  const r = conv.kind === "code" ? parseRemote(conv.workspace) : null;
  if (!r) return state.platform;
  const label = r.host ? `${r.host.label} (${r.host.user ? `${r.host.user}@` : ""}${r.host.host})` : t("remoteServer");
  return {
    os: r.host?.system || t("remoteOs"),
    shell: t("remoteShell"),
    shellGuidance: "Use POSIX/bash syntax. Be careful: this may be a production server — never restart services, change system configuration or delete data unless explicitly asked.",
    remote: label,
  };
}

/** Seuil au-delà duquel seuls des extraits sont joints (knowledge::FULL_CONTEXT_CHARS). */
export const FULL_PROJECT_CHARS = 60_000;

/**
 * Clé des extraits de projet préparés : la conversation, ou `conv:tâche` pour une tâche
 * parallèle (chaque tâche a sa propre question, donc ses propres extraits).
 */
export const projectKey = (convId: string, taskId?: string) => (taskId ? `${convId}:${taskId}` : convId);

function projectFilesFor(conv: Conversation, key = conv.id): string | undefined {
  const p = findProject(conv.projectId);
  if (!p) return undefined;
  const ctx = state.projectCtx.get(key);
  if (ctx) return ctx.text;
  // Pas encore préparé (estimation du contexte) : un gros projet n'est jamais joint en entier.
  return projectChars(p) > FULL_PROJECT_CHARS ? t("projectPromptExcerpts") : undefined;
}

/** Invite système complète : consignes du dossier (AGENTS.md…) et projet inclus. */
export const sysPrompt = (conv: Conversation, key = conv.id) =>
  systemPrompt(conv, state.settings, platformFor(conv), {
    instructions: conv.kind === "code" && conv.workspace ? state.instructions.get(conv.workspace) : undefined,
    project: findProject(conv.projectId),
    projectFiles: projectFilesFor(conv, key),
    nativeSearch: state.platform.nativeSearch,
  });

export const errMsg = (e: unknown) => (typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e));

export const modelInfo = (id: string) => state.models.find((m) => m.id === id);
export const defaultModelFor = (kind: Kind) =>
  (kind === "code" ? state.settings.codeModel : state.settings.defaultModel) || autoModel(kind);

/** Dossier de travail du projet, s'il est toujours autorisé. */
export const projectWorkspace = (id?: string | null) => {
  const ws = findProject(id)?.workspace;
  return ws && state.workspaces.includes(ws) ? ws : undefined;
};

/** Options effectives : celles de la conversation ouverte, sinon du brouillon. */
export const opts = () => {
  const c = state.current;
  return {
    kind: c?.kind ?? state.mode,
    workspace: c ? c.workspace : state.draft.workspace,
    webSearch: c ? !!c.webSearch : state.draft.webSearch,
    mcp: c ? c.mcp !== false : state.draft.mcp,
    systemAccess: !!(c ? c.systemAccess : state.draft.systemAccess),
    imageGen: !!(c ? c.imageGen : state.draft.imageGen),
    // Ancien interrupteur « imageGen » repris comme mode de création « image ».
    media: (() => {
      const m = c ? c.media : state.draft.media;
      return m === undefined ? ((c ? c.imageGen : state.draft.imageGen) ? ("image" as const) : undefined) : m || undefined;
    })(),
    promptId: c ? c.promptId : state.draft.promptId,
    compareModel: (c ? c.compareModel : state.draft.compareModel) ?? "",
    reasoningEffort: (c ? c.reasoningEffort : state.draft.reasoningEffort) ?? "",
    character: c ? c.character : state.draft.character,
    permissionMode: (c ? c.permissionMode : state.draft.permissionMode) ?? "ask",
    projectId: c ? c.projectId : state.draft.projectId,
  };
};

export const toolCtx = (c: Conversation, key = c.id): ToolContext => ({
  workspace: c.kind === "code" ? c.workspace : undefined,
  web: !!c.webSearch,
  mcp: c.mcp !== false,
  system: c.kind === "code" && !!c.systemAccess,
  project: c.projectId && state.projectCtx.get(key)?.mode === "excerpts" ? c.projectId : undefined,
});

export const maxContext = (model: string) => state.models.find((m) => m.id === model)?.maxContextLength ?? null;

/** Tâches d'une conversation (une par exécution en cours ou terminée), pour le panneau des tâches. */
export const tasksOf = (conv: Conversation): Task[] => conv.tasks ?? [];
