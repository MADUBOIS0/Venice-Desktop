# Exécution parallèle de plusieurs agents — document de conception (brouillon v2)

> Statut : **itérations 1 à 4 livrées** (conversations parallèles §6, tâches dans une même
> conversation §7, agent principal et sous-agents §8, bulletin partagé §9) — décisions actées
> (voir §5).

## Décisions actées (récap)

1. **Périmètre : tout.** Chat, agent de code, images, vidéo, musique, transformation,
   transcription — toutes les exécutions peuvent tourner en parallèle.
2. **Conscience mutuelle : d'abord le parallélisme** (option C). Le « bulletin partagé » et
   l'« orchestrateur + délégation » (option B) viendront dans des branches alternatives plus
   tard — le modèle de données ci-dessous réserve leur emplacement.
3. **UI : les tâches continuent en arrière-plan** pendant la navigation (badges/counts,
   panneau des tâches actives), pas de mode « écran bloqué sur le run ».
4. **Conflits de fichiers/git : l'agent les gère** (relire avant d'écrire, détection git).
   Pas de verrou de fichier au MVP ; à réévaluer si l'expérience le justifie.
5. **Une tâche = un sous-ensemble d'une conversation**, et il faut que **les deux** soient
   possibles : plusieurs tâches dans la même conversation, et plusieurs conversations en
   parallèle (chacune avec ses tâches).

---

## 1. État des lieux (pourquoi ce n'est pas trivial)

### 1.1 Côté frontend — l'application est « mono-run »

L'interface entière repose sur un état global **unique** dans `src/state.ts` :

```ts
current: null as Conversation | null,   // UNE seule conversation ouverte
busy: null as { requestId; msgId; stopped; extra? } | null,  // UNE seule exécution
activity: Activity | null,              // UNE seule barre d'activité
lastRun: RunOutcome | null,             // UN seul bilan
approvals: Map<tcId, resolve>,          // approbations globales (pas par run)
pending: { images; files },             // pièces jointes du « prochain » envoi
```

La boucle d'agent (`src/run.ts`) est écrite contre ces globaux :

- `runAgent()` (l. 501) et `runMediaJob()` (l. 652) lisent `state.current` et écrivent
  `state.busy` / `state.activity` / `state.lastRun`.
- `streamTurn()` (l. 281), `runToolCalls()` (l. 413), `compact()` (l. 243), `stop()` (l. 807)
  s'appuient sur `state.busy?.stopped`, `state.approvals`, `state.activity`.
- Le rendu dépend aussi de ces globaux : `thread.ts` (l. 115, 136 « streaming », boutons
  d'action gérés par `state.busy`), `sidebar.ts` (l. 45 badge actif/running, l. 185 arrêt),
  `chrome.ts` (l. 411 `is-streaming`, bouton envoyer/arrêter), `main.ts` (Échap → `stop()`),
  `voice-ui.ts` (`waitIdle` = `while (state.busy) …`), `updates-ui.ts` (l. 51 blocage).

**Conclusion** : « plusieurs tâches en parallèle » = remplacement de ces **5 singleton
globaux** par une collection d'exécutions, puis adaptation de tous les consommateurs. C'est le
gros du travail (et le plus risqué). Le backend, lui, est déjà presque prêt (cf. 1.2).

### 1.2 Côté backend Rust — la concurrence réseau existe déjà

- `chat_stream` (`lib.rs` l. 362) et `run_tool` (l. 430) sont **déjà parallélisables** : chaque
  requête possède son `request_id` → `Arc<Notify>` indépendant dans la map `Streams`.
  Deux appels `api.chat`/`api.runTool` simultanés fonctionnent aujourd'hui (la clé API est
  partagée, ce qui est acceptable).
- Pièges réseau à traiter :
  - **Clé de cache** : `cacheKey: conv.id` (`run.ts` l. 302, 384). Deux runs sur la **même**
    conversation se marcheraient sur la clé de cache Venice. Il faudra un `cacheKey` par
    tâche/run.
  - **MCP** : `McpManager` est un singleton partagé (connexions stdio/HTTP réutilisées). Le
    multiplexage des requêtes est déjà géré par `pending` par id ; à vérifier sous charge
    réelle, notamment pour un même serveur sollicité par deux agents.
  - **E2EE** : sessions mises en cache par modèle (thread-safe déjà) ; pas de blocage.

### 1.3 Persistance — le vrai point dur

`storage.rs` fait des **read-modify-write sans verrou** :

```rust
pub fn save_conversation(app, c) {          // l. 505
  write_secret_json(&conv_dir(app)?.join("<id>.json"), c)?; // écriture du fichier
  let mut idx = read_index(app)?;           // lecture de index.json
  idx.retain(|s| s.id != c.id);             // modification
  idx.push(c.into());                       //
  write_secret_json(&index_path(app)?, &idx) // réécriture
}
```

Deux `save_conversation` concurrents (même conversation **ou** deux conversations différentes)
peuvent **écraser l'`index.json`** de l'autre (perte d'entrée dans la liste), et deux runs sur
la même conversation se disputeraient `conv.json` (dernier écrivain gagne).

**Prérequis réseau/storage** : verrou (mutex) autour du cycle
`index.json` + fichier par conversation, ou réécriture de l'index en « merge » atomique. C'est
nécessaire **même pour deux tâches sur deux conversations distinctes**.

### 1.4 Modèle de données actuel : `Conversation` linéaire

```ts
interface Conversation {
  messages: Message[];        // fil UNIQUE, linéaire
  compaction?: { summary; upto; at };  // résumé des messages < upto
  // …
}
interface Message {
  branches?: { content; …; tail: Message[] }[];  // versions (édition/régénération)
  branch?: number;
}
```

Tout le code lit un fil unique : `toApiMessages()` (`agent.ts` l. 110), `renderConversation()`
(`thread.ts` l. 254), `rerenderMessage()` (l. 269), `conversationUsage()` et `contextTokens()`
(`usage.ts`), la recherche `branches.ts`, l'export Markdown. Le concept « sous-ensemble de
conversation » n'existe pas aujourd'hui (à part l'arbre `branches`, qui porte sur des
*versions* d'un même échange, pas sur des *tâches* simultanées).

### 1.5 Décision de modélisation : approche additive (pas de rupture de schéma)

Plutôt que de remplacer `messages[]` par un arbre `items[]` (réécriture complète du rendu, de
l'export, de la recherche et de l'usage — très risquée), on **conserve le fil linéaire
`messages[]`** et on attache les sous-ensembles par référence :

```ts
interface Message {
  // … existants …
  taskId?: string;      // le message appartient à cette tâche (sous-ensemble du fil)
}

interface Conversation {
  messages: Message[];  // INCHANGÉ : fil unique, ordre chronologique
  tasks?: Task[];       // NOUVEAU : métadonnées des sous-ensembles (optionnel)
}
```

Conséquences :

- **Migration triviale** : un ancien fichier sans `tasks` ni `taskId` reste valide à l'identique
  (tous les messages sont « hors tâche », comportement actuel). Aucune conversion nécessaire.
- Le rendu, l'export, la recherche, l'usage et le branchement continuent de parcourir
  `messages[]` ; on ajoute seulement un **regroupement visuel** par tâche (blocs dans le fil).
- `toApiMessages(task)` envoie les messages **antérieurs** au point de départ de la tâche
  (contexte partagé de la conversation) + le fil complet de la tâche. Un agent « voit » donc ce
  qui s'est passé avant lui, sans recevoir les messages des tâches parallèles en cours.

---

## 2. Conception proposée

### 2.0 Principe général

Transformer « l'exécution » en objet **par run**, détaché de l'*élément affiché* :

```ts
interface RunState {
  id: string;                 // = request id principal du run
  taskId: string;             // sous-ensemble visé dans la conversation
  convId: string;
  busy: { requestId; msgId; stopped; extra? };
  activity: Activity | null;
  approvals: Map<string, decision>;
  outcome: RunOutcome | null;
  startedAt: number;
}
export const state = {
  // …
  runs: new Map<string, RunState>(),       // 1 run actif par tâche (voir modèle)
  activeCount: number,
  // reliquats de compatibilité, lus via accesseurs :
  get busy(): RunState["busy"] | null,     // run de l'élément affiché
  get activity(): Activity | null,
  get lastRun(): RunOutcome | null,
}
```

- `runAgent(task)` / `runMediaJob(task)` reçoivent la **tâche** (plus `state.current`) et
  créent leur `RunState` ; toute la boucle (steps, outils, approbations, compaction, activité,
  stop) lit/écrit **son** `RunState`.
- `saveCurrent()`, `compact()`, `streamTurn()`, `runToolCalls()` sont paramétrés par
  `conv`/`task`/`run` au lieu des globaux.
- L'UI affiche la **tâche sélectionnée** (dans la conversation ouverte) ; les autres exécutions
  continuent en arrière-plan.

### 2.1 Tâche = sous-ensemble de conversation (décision 5)

Modèle **additif** (aucune rupture du schéma existant), cf. §1.5 :

```ts
interface Task {
  id: string;
  title: string;                   // objectif court (libellé sidebar/panneau)
  status: "running" | "waiting" | "done" | "stopped" | "error";
  createdAt: number;
  updatedAt: number;
  /** Point de départ dans le fil : les messages < fromIndex forment le contexte partagé. */
  fromIndex: number;
  summary?: string;                // bilan produit à la fin (synthèse)
  parentTaskId?: string;           // réservé : délégation (option B)
  // bulletin de conscience (branche alternative plus tard) :
  // journal?: string;             // contenu du .venice/tasks/<id>.md
  // deps?: string[];              // tâches dont celle-ci attend le résultat
}

interface Message {
  // … existants inchangés …
  taskId?: string;                 // rattachement du message à une tâche (optionnel)
}

interface Conversation {
  messages: Message[];             // INCHANGÉ : fil linéaire, ordre chronologique
  tasks?: Task[];                  // NOUVEAU (optionnel) : métadonnées des sous-ensembles
}
```

- L'**appartenance** d'un message à une tâche est portée par `Message.taskId` ; `Task.fromIndex`
  est juste un accélérateur (les messages d'une tâche = ceux dont `taskId === task.id`, il n'y
  a pas de duplication).
- **Plusieurs tâches dans la même conversation** : chaque tâche est un **sous-ensemble
  contigu** du fil, chacun avec sa propre boucle, sa propre activité et son propre `RunState`.
  Le fil reste un seul `messages[]` ; on ajoute seulement un **regroupement visuel** (les
  messages d'une même tâche forment un bloc).
- **Plusieurs conversations en parallèle** : chacune a ses tâches ; la sidebar badge les
  conversations qui ont des tâches actives.
- **`toApiMessages(task)`** : envoie les messages **antérieurs** au `fromIndex` (contexte
  partagé de la conversation) **puis les messages de la tâche**. Un agent d'une tâche voit donc
  ce qui s'est passé avant le lancement, sans recevoir en continu les messages des tâches
  parallèles (ils ne seront visibles que via leurs `summary`, lors d'une future étape
  « bulletin » — décision 2).
- **`renderConversation()` / `rerenderMessage()`** : continuent de parcourir `messages[]` ;
  le regroupement par tâche est un simple habillage (bordures/listes) détecté à partir de
  `message.taskId`, sans toucher au moteur de rendu.
- **Usage/contexte/export/recherche** : restent inchangés (ils lisent déjà `messages[]`) ;
  `contextTokens()` peut optionnellement évaluer la fenêtre de la tâche affichée.

**Migration** : aucune nécessaire — un fichier sans `tasks`/`taskId` se comporte exactement
comme avant. Au premier lancement d'une *nouvelle* tâche dans une conversation, on crée
`Conversation.tasks` et on marque les messages concernés.

### 2.2 Plusieurs tâches en parallèle (MVP — décisions 1 et 3)

- **Chat** : même boucle que l'agent de code (limite d'étapes réduite). Une question posée
  pendant qu'une autre tourne crée une **nouvelle tâche** dans la même conversation (deux
  réponses simultanées dans le fil), ou attend (configurable).
- **Générations** (image, vidéo, musique, transformation) : `runMediaJob` devient une tâche
  comme les autres — une génération peut tourner pendant qu'on discute ailleurs.
- **Transcription de fichiers / dictée vocale** (`audio.rs`, `voice-ui.ts`) : restent des
  **opérations uniques (bloquantes)** au MVP — décision 4. Le code doit simplement admettre
  l'état « occupé » global de ces opérations (elles attendent la fin de leur propre flux, pas
  des autres tâches).
- **UI** :
  - Sidebar : badge « en cours » par conversation active + compteur global ; ordre de tri
    optionnel « tâches actives d'abord ».
  - **Panneau « tâches »** : liste des tâches actives (toutes conversations confondues) avec
    mini-état (phase, durée), bouton « ouvrir »/« arrêter ». C'est le point d'entrée
    arrière-plan (décision 3) : on navigue librement, le panneau rappelle ce qui tourne.
  - Barre d'activité : rendue pour la **tâche sélectionnée** ; un indicateur global « N tâches
    en cours » dans la topbar saute à la prochaine tâche active.
  - `Échap` / bouton « stop » arrête la **tâche sélectionnée** (décision 3) ; le panneau
    « tâches » expose un bouton « tout arrêter ».
  - Approbations : chaque carte d'outil reste liée à **son** run ; une **file d'attente
    « approbations en attente »** (badge sur le panneau tâches) est prévue pour gérer deux
    agents qui attendent simultanément.
  - Mode vocal (`voice-ui.ts`) : « attendre la fin de la tâche affichée » plutôt que
    `state.busy` global.
  - Mises à jour (`updates-ui.ts`) : autoriser l'installation quand *aucune* tâche ne tourne
    (au lieu d'un seul `state.busy`).

### 2.3 Conscience mutuelle (décision 2 — différée, mais préparée)

En **première itération : rien d'autre que le parallélisme.** La fondation (réservée dans le
modèle) pour les branches futures :

- **Bulletin partagé (branche alt. A)** : chaque tâche de code écrit/actualise
  `.venice/tasks/<taskId>.md` (état, ce qu'elle fait, fichiers touchés, décisions) ; à chaque
  étape un agent lit un **résumé court des autres tâches actives** et l'injecte dans l'invite
  système. → conscience de base (quasi gratuite une fois `Task.summary`/`Task.journal` en
  place).
- **Orchestrateur + délégation (branche alt. B)** : un run « chef » lance des sous-agents
  (chacun = une `Task` avec `parentTaskId`), attend leurs résultats, les synthétise. Réutilise
  les primitives du 2.0/2.1 (chaque sous-agent = un `RunState` + une `Task`).

### 2.4 Conflits de fichiers / git (décision 4)

- Pas de verrou. Deux agents qui éditent le même fichier sont possibles ; l'agent relit avant
  d'écrire (comportement déjà promu dans le prompt système) et le panneau git
  (`git-ui.ts`) reflète les modifs de tous les agents (le `scheduleGitRefresh()` existant est
  déjà global — compatible).
- Chaque tâche peut être lancée sur sa **propre branche git** (option future, documentée) pour
  réduire les collisions.
- La politique d'approbation (`Tout demander` / `Modifs auto` / `Autonome`) reste **par
  conversation** (contrôle granulaire des sous-tâches).

### 2.5 Budget / usage

- Le suivi est déjà global (`api.recordUsage`, `checkBudget`, budget mensuel). Rien à changer :
  chaque run incrémente le journal global ; protection contre les doubles alertes en cas de
  multiples fins simultanées.

---

## 3. Plan de travail (esquisse)

1. **Branche** : créer `feat/multi-agent` depuis `main`.
2. **Backend — storage** : sérialiser les écritures (`index.json` + fichier conversation) via un
   mutex global (ou par conversation) dans `storage.rs` ; adapter `list/index` à la lecture
   tolérante `messages` → `items`/`tasks` (migration). Tests Rust.
3. **Modèle de données frontend** : types `Task`/`ThreadItem`, `state.runs`, accesseurs de
   compatibilité ; migration des conversations à l'ouverture.
4. **Recâblage de la boucle** : `runAgent`/`runMediaJob`/`runToolCalls`/`compact`/`stop` sur
   `RunState` + `Task` ; `toApiMessages` multi-tâches (contexte conversation + fil tâche).
5. **Rendu** : `renderConversation`/`rerenderMessage` sur `items` ; cartes de tâches
   (ouvertes/réduites) ; badges sidebar ; panneau « tâches » ; approbations par run.
6. **Cache clé par run** (et points réseau du 1.2).
7. **Générations, chat, transformation, vocal** : migration des exécutions restantes.
8. **Tests** : e2e multi-tâches (mock Venice) ; `npm run build`, `cargo clippy`, `cargo test`,
   `npm run test:e2e`.

## 4. Risques majeurs

- **Régressions UI** : 5 globaux remplacés + fil linéaire → `items`. Surface de modification la
  plus importante du projet ; à faire par étapes testables (d'abord `RunState` sans changer le
  rendu, puis `items`, puis le panneau).
- **Courses de persistance** : priorité n°1 au niveau storage, sinon perte d'historique
  (écrasements d'`index.json` / `conv.json` entre tâches simultanées).
- **Écritures concurrentes sur le worktree** : conflits git/fichiers inévitables sans locking —
  accepté (décision 4), à surveiller (peut dégrader la confiance des agents dans leurs edits).
- **Cost / contexte** : plusieurs agents simultanés x tokens = budget mensuel atteint plus
  vite ; l'alerte existe déjà, mais l'utilisateur doit en être conscient.
- **MCP partagé sous charge** : un serveur unique sollicité par N agents — à éprouver
  (timeouts, stdio bloquant). Vérifier le multiplexage de `mcp.rs` en conditions réelles.

## 5. Décisions de cadrage (validées)

1. **Migration du format** : ~~lecture tolérante (`messages` absorbé en `items`), écriture
   systématique au nouveau format (option 3)~~ → remplacé (déc. 2026) par le **modèle additif**
   du §1.5/§2.1 : `messages[]` inchangé + `Message.taskId` et `Conversation.tasks` optionnels.
   Aucune migration, fichiers lisibles par les anciennes versions. ✅
2. **Tâche d'une conversation Chat** : une nouvelle question pendant qu'une réponse tourne
   crée une **tâche parallèle** (deux réponses dans le fil). ✅
3. **Arrêt (Échap / stop)** : arrête la **tâche sélectionnée** ; le panneau « tâches » expose
   un bouton « tout arrêter ». ✅
4. **Transcription de fichiers / dictée vocale** : restent des **opérations uniques
   (bloquantes)** au MVP. ✅

## 6. Itération 1 — conversations parallèles (livrée)

Périmètre retenu : **une exécution par conversation**, plusieurs conversations en parallèle, et
changement de conversation libre pendant la génération (comme les sessions de Claude Code
Desktop). Les tâches multiples dans une même conversation (§2.1) viennent ensuite.

- **Conversations « vivantes »** (`state.live`) : l'objet `Conversation` d'une exécution reste en
  mémoire jusqu'à sa fin ; `openConversation` le réutilise au lieu de relire le disque. La boucle
  enregistre **sa** conversation (`saveConv(conv)`, plus `saveCurrent()`) et ne redessine que si
  elle est affichée (`shown(conv)`).
- **`RunState` par conversation** (`state.runs`) : `busy`, `activity`, `approvals`, `lastRun`,
  `queued`. Les accesseurs `state.busy`/`activity`/`approvals`/`lastRun` sont en lecture seule
  et désignent la conversation affichée.
- **File d'attente** : réglage `maxParallelRuns` (défaut 4, Réglages → Agent). Au-delà, la tâche
  affiche « En file d'attente » et démarre dès qu'une place se libère (FIFO). Arrêter une tâche
  en attente la termine aussitôt.
- **Arrêt** : Échap / bouton arrête la conversation affichée (`stop`), `stopRun(run)` une tâche
  précise, `stopAll()` toutes.
- **Panneau des tâches** (`tasks-ui.ts`) : indicateur « N tâches » dans la barre du haut,
  liste des exécutions actives (phase, durée, en attente / approbation requise), ouvrir,
  arrêter, tout arrêter. Rafraîchi par l'événement `venice:runs`.
- **Notifications in-app** : toast quand une tâche en arrière-plan se termine ou demande une
  approbation ; marqueurs `running` / `waiting` dans la barre latérale.
- **Sûreté** : supprimer une conversation en cours l'arrête et elle n'est jamais réenregistrée ;
  renommer agit sur l'objet vivant ; les mises à jour attendent qu'aucune tâche ne tourne.
- **Clé de cache** par exécution (`${conv.id}:${run.id}`) — déjà en place.

## 7. Itération 2 — plusieurs tâches dans une même conversation (livrée)

Modèle **additif** (§1.5, décision §5.1) : `messages[]` inchangé, `Message.taskId` et
`Conversation.tasks` optionnels ; un fichier sans tâches se lit et se comporte comme avant.

- **Création** : envoyer un message pendant qu'une exécution tourne dans la conversation démarre
  une **tâche** (`startTask`) — la question porte le `taskId`. Composeur vide pendant une
  exécution : le bouton (et Échap) arrête la tâche suivie.
- **Exécutions par run** : `state.runs` est indexé par identifiant de run (exécutions actives
  seulement) ; `runsOf(convId)`, `runOfTask(convId, taskId)` ; `state.selectedRun` = tâche suivie
  par conversation (barre d'activité, Échap), `runFor` retombe sur la plus récente ;
  `state.lastRuns` = dernier bilan par conversation.
- **Contexte isolé** : chaque run garde ses messages (`own`, question de départ comprise) et un
  contexte figé au démarrage (`context` = le fil, moins le travail en cours des autres runs).
  `apiView()` envoie contexte + messages propres, compaction recalée. Une tâche ne voit donc ni
  la question ni la réponse inachevée d'une tâche parallèle.
- **Blocs contigus** : `place()` insère chaque nouveau message juste après le dernier message
  du même run. Les blocs restent contigus dans `messages[]`, donc l'historique reste valide pour
  l'API (appels d'outils suivis de leurs résultats) même avec plusieurs écrivains, et les tours
  suivants (fil complet) voient des blocs entiers.
- **Fil** : les messages d'une tâche sont regroupés dans `<section class="task-block">` avec un
  en-tête (titre, statut en cours / approbation requise / en file / terminée / arrêtée /
  erreur, bouton d'arrêt). Avec plusieurs runs, cliquer dans un bloc le fait suivre.
- **Statut persistant** : `Task.status` passe à done / stopped / error en fin d'exécution ; une
  tâche restée « running » (application fermée) s'affiche « arrêtée ».
- **Compaction** : automatique suspendue tant que plusieurs runs tournent dans la conversation ;
  quand elle a lieu, le résumé couvre tout le fil (blocs terminés compris).
- **Régénérer / modifier** : seulement conversation au repos (comme avant) ; les blocs suivants
  passent dans la branche (récupérables). Régénérer dans un bloc de tâche relance cette tâche.
- **Limites connues** : `conv.model`, le mode d'approbation et les extraits de projet
  (`projectCtx`) restent par conversation, partagés par ses tâches.
## 8. Itération 3 — agent principal et sous-agents (option B, livrée)

Choix validés : **outil de délégation** décidé par le modèle (comme l'outil Agent de Claude
Code), **l'agent principal attend** ses sous-agents, **carte dans le tour de l'agent principal**,
**mêmes outils et mêmes approbations** que la conversation, sans délégation imbriquée.

- **Outil `delegate`** (`agent.ts`, `delegateToolDef`) : proposé en mode Code à l'agent principal
  (jamais en Chat, ni avec un modèle E2EE, ni à un sous-agent), géré par l'application et jamais
  envoyé au backend. Arguments : `description` (titre court) et `prompt` (consigne complète). Tous
  les appels `delegate` d'un même tour partent ensemble, en parallèle (au plus `MAX_SUBAGENTS` = 6 ;
  au-delà, ou consigne vide, l'appel reçoit une erreur). Aucune approbation pour la délégation
  elle-même : ce sont les actions des sous-agents qui en demandent.
- **Sous-agent = un `RunState`** avec `sub = { parent, host, rec }` (`run.ts`, `runSubagent`) et
  `taskId = rec.id` (clé de cache, extraits de projet et approbations propres). Il réutilise la
  boucle d'agent ; `place`, `apiView`, `lastOwn`, `sysFor`, `redraw` et `repaint` aiguillent vers
  son propre fil. Il ne voit que sa consigne et ses tours (pas la conversation), avec l'invite
  système de la conversation plus `SUBAGENT_PROMPT` (travailler seul, relire avant d'écrire,
  finir par un rapport). Pas de compaction.
- **Stockage** : le déroulé vit dans l'appel d'outil (`ToolCallRec.subagent: SubagentRec` —
  titre, statut, modèle, messages, rapport), donc hors de `messages[]` : l'historique de l'agent
  principal reste valide et ne contient que les rapports (résultats d'outil, tronqués à 30 000
  caractères). Le champ est conservé tel quel par `storage.rs` (`#[serde(flatten)]`). La
  consommation des sous-agents est comptée dans `extraUsage`. (`Task.parentTaskId`, réservé, n'est
  pas utilisé.)
- **File d'attente** : chaque sous-agent prend une place (`maxParallelRuns`). Pendant l'attente,
  l'agent principal rend la sienne puis la reprend : pas d'interblocage, même avec une seule place
  (les sous-agents passent alors l'un après l'autre).
- **Arrêt** : arrêter l'agent principal (Échap, bouton, panneau) arrête ses sous-agents — Échap
  vise toujours l'agent principal, même si l'on suit un sous-agent ; arrêter un sous-agent (bouton
  de sa carte, panneau des tâches) n'arrête que lui — l'agent principal reçoit « n'a pas terminé »
  avec le rapport partiel et continue.
- **Refus** : refuser une action d'un sous-agent arrête les autres sous-agents de la délégation et
  met l'agent principal en pause (« refusé »), comme un refus dans le fil : la main revient à
  l'utilisateur.
- **Fil** : chaque appel `delegate` devient une carte `.subagent` (titre, statut, étape en cours,
  bouton d'arrêt, déroulé repliable avec la consigne et les tours, rapport final). Une approbation
  demandée par un sous-agent ouvre son déroulé ; le clic est résolu dans le sous-agent de la carte.
  Pendant qu'un sous-agent travaille, seuls ses messages modifiés sont redessinés dans sa carte
  (`rerenderSubagent`, une fois par frame) : les boutons des cartes voisines, le déroulé déplié et
  son défilement restent en place. L'état déplié des cartes survit aux re-rendus (`data-key`).
- **Panneau des tâches** : les sous-agents y figurent (« conversation › sous-agent »), avec
  ouvrir (défile jusqu'à la carte) et arrêter ; la barre d'activité de l'agent principal affiche
  « Sous-agents au travail · n/m terminés ».
- **Limites connues** : le déroulé et le rapport des sous-agents ne sont ni indexés par la
  recherche plein texte ni exportés en Markdown (l'export ne montre que l'appel `delegate` et le
  début de sa consigne, comme pour les autres outils) ; une conversation fermée
  pendant une délégation affiche ses sous-agents « arrêtés » ; pas de verrou de fichiers entre
  sous-agents (décision 4 : la consigne leur demande de relire avant d'écrire).

## 9. Itération 4 — bulletin partagé (option A, livrée)

Choix validés : bulletin **tenu par l'application** (rien n'est écrit dans le projet), entrées
**automatiques + notes des agents**, visibilité **par dossier de projet** (toutes conversations
confondues), agents **en cours et terminés depuis le démarrage** de celui qui lit.

- **Entrées** (`bulletin.ts`) : une par exécution du mode Code travaillant dans un dossier de
  projet (hors E2EE) — fil principal, tâche ou sous-agent. L'application y note le titre
  (« conversation › tâche »), le statut et l'étape en cours (lus sur l'exécution), les fichiers lus
  et modifiés et les commandes lancées (appels d'outils réussis), puis le bilan final (début de la
  dernière réponse), gardé aussi dans `Task.summary`. En mémoire seulement : les entrées terminées
  sont oubliées après 2 h (60 au plus).
- **Notes** : outil `post_note` (géré par l'application, sans approbation) proposé aux agents du
  mode Code : une ou deux phrases (décision, fichiers sur le point d'être modifiés, avertissement).
  La carte de l'appel montre la note à l'utilisateur.
- **Lecture** : à chaque étape, un résumé `<bulletin>` des autres agents du même dossier (en cours,
  ou terminés depuis le démarrage du lecteur ; 8 au plus, ~4 000 caractères) est ajouté au
  **dernier message de la requête**, jamais enregistré : le début de l'historique ne change pas et
  le cache de contexte reste valable. Rien n'est ajouté quand l'agent est seul. Le résumé précise
  le lien (« your lead agent », « another sub-agent of your lead », « same conversation »…), demande
  de ne pas modifier un fichier qu'un autre agent en cours modifie et de relire ceux qu'un autre a
  changés, et présente les notes comme des informations, pas des consignes de l'utilisateur.
- **Sûreté** : tout texte d'un autre agent (titre, note, bilan, étape, chemins, commandes) est mis
  sur une ligne et ses chevrons remplacés (`‹ ›`) : il ne peut pas fermer le cadre `<bulletin>`.
  Les agents d'**autres conversations** sont filtrés selon le lecteur : rien pour un modèle non
  privé (leur contenu ne part pas chez un tiers) ; en mode « Autonome », seulement statut,
  fichiers et commandes, sans titre, notes ni bilans (une note rédigée ailleurs ne doit pas
  déclencher d'action sans approbation). Supprimer une conversation retire ses entrées.
- **Bilan** : la réponse finale (dernier tour sans appel d'outil) d'une exécution terminée ; aucun
  pour une exécution arrêtée ou en erreur. Dossiers comparés après normalisation (préfixe `\\?\`,
  séparateur final, casse des chemins Windows).
- **Panneau des tâches** : chaque ligne montre les fichiers modifiés et la dernière note de l'agent.
- **Limites connues** : pas de verrou (décision 4) — le bulletin informe, il n'empêche rien ;
  chemins tels que donnés aux outils (pas de normalisation) ; le bulletin est perdu à la fermeture
  de l'application (seuls les bilans des tâches restent, dans leurs conversations).
