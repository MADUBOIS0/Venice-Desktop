// Sous-agents (outil `delegate` de l'agent principal, mode Code) : exécution en parallèle avec un
// contexte isolé, cartes dans le fil et panneau des tâches, approbations dans la carte, arrêts,
// file d'attente et conservation du déroulé à la réouverture.
// Le faux serveur répond à « DÉLÈGUE consigne 1 || consigne 2 » par un appel `delegate` par
// consigne, puis par une synthèse des rapports ; « LENT n étiquette » diffuse en n secondes.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { requests, sansBulletin, slowStreams } from "./mock-venice.mjs";
import { idle, launch, send as sendTo, setValue, step as stepOf } from "./harness.mjs";

let app;
let d;

before(async () => {
  app = await launch(({ root, data }) => {
    const workspace = join(root, "projet");
    mkdirSync(workspace, { recursive: true });
    writeFileSync(join(data, "workspaces.json"), JSON.stringify([workspace]));
  });
  d = app.d;
});

after(() => app?.close());

const step = (t, name, fn) => stepOf(t, d, name, fn);
const send = (text) => sendTo(d, text);
const ESCAPE = "";
const SUB = "You are a sub-agent.";

/** Attend (côté test) une condition, éventuellement asynchrone ; renvoie sa valeur. */
async function until(fn, message, timeout = 15000) {
  const end = Date.now() + timeout;
  let last;
  while (Date.now() < end) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) {
      last = e;
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Délai dépassé : ${message} (dernier résultat : ${JSON.stringify(last)})`);
}

const stream = (label) => slowStreams.find((s) => s.label === label);
const streaming = () => d.exec(() => document.querySelector("#app").classList.contains("is-streaming"));

const text = (c) => (typeof c === "string" ? c : (c ?? []).map((p) => p.text ?? "").join(""));
/** Requêtes de chat reçues par le faux serveur. */
const chats = () => requests.filter((r) => !r.path && Array.isArray(r.messages));
const isSub = (r) => text(r.messages.find((m) => m.role === "system")?.content).includes(SUB);
const toolNames = (r) => (r.tools ?? []).map((x) => x.function?.name);
/**
 * Requêtes d'un sous-agent, reconnu à sa consigne (premier message utilisateur, sans le bulletin
 * partagé que l'application ajoute au dernier message quand d'autres agents travaillent).
 */
const subRequests = (brief) => chats().filter((r) => isSub(r) && sansBulletin(text(r.messages.find((m) => m.role === "user")?.content)) === brief);
/** Requêtes de l'agent principal dont la question contient `needle`. */
const leadRequests = (needle) => chats().filter((r) => !isSub(r) && JSON.stringify(r.messages).includes(needle));

/** Cartes des sous-agents affichées dans le fil. */
const cards = () =>
  d.exec(() =>
    [...document.querySelectorAll("#messages .tool.subagent[data-subagent]")].map((c) => ({
      id: c.dataset.subagent,
      status: c.querySelector(".subagent-head")?.dataset.status ?? "",
      title: c.querySelector(".subagent-title")?.textContent ?? "",
      brief: c.querySelector(".subagent-brief")?.textContent ?? "",
      log: c.querySelector(".subagent-log")?.textContent ?? "",
      logOpen: !!c.querySelector(".subagent-log")?.open,
      report: c.querySelector(".subagent-report")?.textContent ?? "",
      stop: !!c.querySelector("[data-subagent-stop]"),
    })),
  );

/** Attend que les cartes vérifient `ok` ; renvoie les cartes. */
const waitCards = (ok, message, timeout = 15000) =>
  until(async () => {
    const c = await cards();
    return ok(c) && c;
  }, message, timeout);

const statuses = (c) => c.map((x) => x.status);

/** Clic réel sur un élément souvent redessiné (flux en cours) : nouvel essai si l'élément a changé. */
async function clickLive(css) {
  for (let i = 0; ; i++) {
    try {
      return await d.click(css);
    } catch (e) {
      if (i >= 4) throw e;
      await new Promise((r) => setTimeout(r, 100));
    }
  }
}

const currentId = () => d.waitFor(() => document.querySelector("#conv-list .conv.active")?.dataset.id, { message: "conversation affichée" });

/** Conversation enregistrée sur le disque, une fois `ok(conv)` vérifiée. */
const saved = (id, ok, message) =>
  until(() => {
    const conv = JSON.parse(readFileSync(join(app.dirs.data, "conversations", `${id}.json`), "utf8"));
    return ok(conv) && conv;
  }, message, 30000);

/** Appels `delegate` enregistrés dans une conversation. */
const delegations = (conv) => conv.messages.flatMap((m) => (m.toolCalls ?? []).filter((tc) => tc.name === "delegate"));

/** Nouvelle session de code dans le dossier de projet de test. */
async function newSession() {
  await d.click("#new-chat");
  await d.waitText(".welcome", "Nouvelle session de code");
  await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur libre" });
  if (!(await d.exec(() => !!document.querySelector(".welcome .ws-current")))) await d.click(".welcome [data-ws]");
  await d.waitVisible(".welcome .ws-current");
}

/** Réglage « Tâches simultanées max ». */
async function setMaxParallel(n) {
  await d.click("#open-settings");
  await d.waitFor(() => document.querySelector("#settings").open, { message: "réglages ouverts" });
  await d.click('.settings-tabs [data-tab="code"]');
  await d.waitVisible("#s-max-parallel");
  await setValue(d, "#s-max-parallel", String(n), "input");
  await d.click("#settings-save");
  await d.waitFor(() => !document.querySelector("#settings").open, { message: "réglages enregistrés" });
  assert.equal(JSON.parse(readFileSync(join(app.dirs.config, "settings.json"), "utf8")).maxParallelRuns, n, "réglage enregistré");
}

test("sous-agents (délégation)", async (t) => {
  let first = "";

  await step(t, "délégation : sous-agents en parallèle, contexte isolé, synthèse", async () => {
    await d.click('.mode-tabs [data-mode="code"]');
    await d.waitText(".welcome", "Nouvelle session de code");
    await d.click(".welcome [data-ws]");
    await d.waitVisible(".welcome .ws-current");
    await send("DÉLÈGUE LENT 8 alpha || LENT 8 beta");

    // Une carte par appel `delegate`, les deux en cours en même temps.
    let c = await waitCards((x) => x.length === 2 && x.every((k) => k.status === "running"), "deux sous-agents en cours");
    assert.deepEqual(c.map((k) => k.title), ["Sous-tâche 1", "Sous-tâche 2"]);
    assert.ok(c[0].brief.includes("LENT 8 alpha") && c[1].brief.includes("LENT 8 beta"), "consigne dans chaque carte");
    assert.ok(c.every((k) => k.stop), "bouton d'arrêt sur chaque sous-agent actif");
    assert.notEqual(c[0].id, c[1].id);
    await until(() => stream("alpha") && stream("beta"), "deux flux de sous-agents démarrés");
    first = await currentId();

    // Panneau des tâches : l'agent principal et ses deux sous-agents, titrés « conversation › sous-agent ».
    await d.click("#tasks-btn");
    const titles = await d.waitFor(
      () => {
        const r = [...document.querySelectorAll("#tasks-panel .task-row")];
        return r.length === 3 && r.map((x) => x.querySelector(".task-title")?.textContent ?? "");
      },
      { message: "trois lignes dans le panneau des tâches" },
    );
    const lead = titles.find((x) => !x.includes(" › "));
    assert.ok(lead?.startsWith("DÉLÈGUE"), `ligne de l'agent principal : ${titles}`);
    assert.deepEqual(titles.filter((x) => x !== lead).sort(), [`${lead} › Sous-tâche 1`, `${lead} › Sous-tâche 2`]);
    await d.click("#tasks-btn");
    await d.waitFor(() => document.querySelector("#tasks-panel").hidden, { message: "panneau des tâches fermé" });

    // Synthèse de l'agent principal une fois les deux rapports reçus.
    await d.waitText("#messages", "Synthèse des sous-agents", 60000);
    await idle(d);
    c = await waitCards((x) => x.length === 2 && x.every((k) => k.status === "done"), "sous-agents terminés");
    assert.ok(c[0].report.includes("alpha clémentine") && c[1].report.includes("beta clémentine"), "rapport dans chaque carte");
    assert.ok(c.every((k) => !k.stop), "plus de bouton d'arrêt");
    const [a, b] = [stream("alpha"), stream("beta")];
    assert.ok(!a.aborted && !b.aborted, "flux complets");
    assert.ok(a.start < b.end && b.start < a.end, `flux simultanés (${a.start}–${a.end} / ${b.start}–${b.end})`);
    const final = await d.exec(() => [...document.querySelectorAll("#messages .msg.assistant:not(.nested)")].at(-1)?.innerText ?? "");
    assert.match(final, /Synthèse des sous-agents/);
    assert.ok(final.includes("alpha clémentine") && final.includes("beta clémentine"), final);

    // Agent principal : outil `delegate` proposé, puis synthèse demandée après la fin des deux flux.
    const leads = leadRequests("DÉLÈGUE LENT 8 alpha");
    assert.equal(leads.length, 2, "deux requêtes de l'agent principal (délégation, synthèse)");
    assert.ok(toolNames(leads[0]).includes("delegate"), "outil delegate proposé à l'agent principal");
    assert.ok(!isSub(leads[0]), "invite système de l'agent principal sans consignes de sous-agent");
    const synth = leads[1];
    assert.equal(synth.messages.at(-1).role, "tool");
    assert.ok(synth.at >= Math.max(a.end, b.end), "synthèse demandée après les deux sous-agents");
    const results = synth.messages.filter((m) => m.role === "tool").map((m) => text(m.content));
    assert.equal(results.length, 2);
    assert.ok(results[0].includes("alpha clémentine") && results[1].includes("beta clémentine"), "rapport final de chaque sous-agent en résultat d'outil");

    // Sous-agents : invite système + consigne seulement, sans `delegate`.
    for (const brief of ["LENT 8 alpha", "LENT 8 beta"]) {
      const subs = subRequests(brief);
      assert.equal(subs.length, 1, `une requête pour le sous-agent « ${brief} »`);
      const [r] = subs;
      assert.deepEqual(r.messages.map((m) => m.role), ["system", "user"], "consigne seule, sans le fil de l'agent principal");
      // Le bulletin partagé nomme l'agent principal (titre de la conversation) : seul le reste compte.
      const own = r.messages.map((m) => sansBulletin(text(m.content)));
      assert.ok(!own.some((c) => c.includes("DÉLÈGUE")), "le sous-agent ne voit pas la question de l'utilisateur");
      assert.equal(own[1], brief, "consigne transmise telle quelle");
      assert.ok(toolNames(r).length > 0, "le sous-agent a les outils du projet");
      assert.ok(!toolNames(r).includes("delegate"), "pas de délégation pour un sous-agent");
    }

    // Enregistrement : le déroulé vit dans l'appel `delegate`, hors du fil.
    const conv = await saved(first, (x) => delegations(x).length === 2 && delegations(x).every((tc) => tc.subagent?.status === "done") && x.messages.length === 3, "sous-agents enregistrés « done »");
    assert.deepEqual(conv.messages.map((m) => m.role), ["user", "assistant", "assistant"]);
    for (const [i, tc] of delegations(conv).entries()) {
      const label = ["alpha", "beta"][i];
      assert.equal(tc.subagent.messages[0].content, `LENT 8 ${label}`);
      assert.ok(tc.subagent.messages.at(-1).content.endsWith(`${label} clémentine.`));
      assert.ok(tc.subagent.report.endsWith(`${label} clémentine.`));
      assert.equal(tc.status, "done");
    }
  });

  await step(t, "réouverture : cartes et rapports conservés", async () => {
    await newSession();
    await d.exec(() => document.querySelectorAll("#messages .tool.subagent").length).then((n) => assert.equal(n, 0));
    await d.click(`#conv-list .conv[data-id="${first}"] .conv-title`);
    await d.waitFor((i) => document.querySelector("#conv-list .conv.active")?.dataset.id === i, { args: [first], message: "conversation de délégation affichée" });
    const c = await waitCards((x) => x.length === 2, "cartes des sous-agents réaffichées");
    assert.deepEqual(statuses(c), ["done", "done"]);
    assert.deepEqual(c.map((k) => k.title), ["Sous-tâche 1", "Sous-tâche 2"]);
    assert.ok(c[0].report.includes("alpha clémentine") && c[1].report.includes("beta clémentine"), "rapports conservés");
    assert.ok(c[0].log.includes("Fin de la réponse lente : alpha") && c[1].log.includes("Fin de la réponse lente : beta"), "déroulés conservés");
    assert.ok(c.every((k) => !k.stop && !k.logOpen), "cartes terminées, déroulé replié");
    await d.waitText("#messages", "Synthèse des sous-agents");
    assert.equal(await streaming(), false);
  });

  await step(t, "approbation dans la carte d'un sous-agent", async () => {
    await newSession();
    assert.equal(await d.exec(() => document.querySelector("#perm-select").value), "ask");
    await send("DÉLÈGUE EXÉCUTE echo sous-agent-e2e");

    // La commande attend l'approbation : le déroulé du sous-agent s'ouvre avec la carte.
    const c = await waitCards((x) => x.length === 1 && x[0].status === "waiting", "sous-agent en attente d'approbation");
    assert.ok(c[0].logOpen, "déroulé ouvert pendant l'approbation");
    await d.waitVisible('.tool.subagent .subagent-log .tool.pending [data-approve="allow"]');
    assert.equal(await d.exec(() => document.querySelectorAll("#messages .tool.pending:not(.subagent .tool)").length), 0, "aucune approbation hors de la carte");
    assert.equal(subRequests("EXÉCUTE echo sous-agent-e2e").length, 1, "rien exécuté avant l'approbation");
    await d.click('.tool.subagent .tool.pending [data-approve="allow"]');

    await d.waitText("#messages", "Synthèse des sous-agents", 30000);
    await idle(d);
    const done = await waitCards((x) => x.length === 1 && x[0].status === "done", "sous-agent terminé");
    assert.ok(done[0].report.includes("sous-agent-e2e"), `rapport : ${done[0].report}`);
    const subs = subRequests("EXÉCUTE echo sous-agent-e2e");
    assert.equal(subs.length, 2, "le sous-agent relancé avec le résultat de la commande");
    assert.deepEqual(subs[1].messages.map((m) => m.role), ["system", "user", "assistant", "tool"]);
    assert.ok(text(subs[1].messages.at(-1).content).includes("sous-agent-e2e"), "commande exécutée après l'approbation");
    assert.equal(await d.exec(() => document.querySelectorAll("#messages [data-approve]").length), 0, "plus de demande d'approbation");
  });

  await step(t, "Échap arrête l'agent principal et ses sous-agents", async () => {
    await newSession();
    await send("DÉLÈGUE LENT 30 kilo || LENT 30 lima");
    await waitCards((x) => x.length === 2 && x.every((k) => k.status === "running"), "deux sous-agents en cours");
    await until(() => stream("kilo") && stream("lima"), "deux flux de sous-agents démarrés");
    const conv = await currentId();

    await d.pressKeys(ESCAPE);
    await until(() => stream("kilo")?.aborted && stream("lima")?.aborted, "flux des sous-agents interrompus côté serveur");
    await idle(d);
    const c = await waitCards((x) => x.length === 2 && x.every((k) => k.status === "stopped"), "sous-agents arrêtés");
    assert.ok(c.every((k) => !k.stop), "plus de bouton d'arrêt");
    await d.waitText("#activity", "Arrêté");
    // Pas de synthèse : l'agent principal s'est arrêté avec ses sous-agents.
    assert.ok(!(await d.text("#messages")).includes("Synthèse des sous-agents"));
    assert.equal(leadRequests("DÉLÈGUE LENT 30 kilo").length, 1, "aucune requête de l'agent principal après l'arrêt");
    const s = await saved(conv, (x) => delegations(x).length === 2 && delegations(x).every((tc) => tc.subagent?.status === "stopped"), "sous-agents enregistrés « stopped »");
    assert.ok(delegations(s).every((tc) => !tc.subagent.report?.includes("clémentine")), "réponses incomplètes");
  });

  await step(t, "arrêt d'un seul sous-agent : l'agent principal continue", async () => {
    await newSession();
    await send("DÉLÈGUE LENT 30 mike || LENT 8 november");
    let c = await waitCards((x) => x.length === 2 && x.every((k) => k.status === "running"), "deux sous-agents en cours");
    assert.ok(c[0].brief.includes("mike"));
    await until(() => stream("mike") && stream("november"), "deux flux de sous-agents démarrés");

    // Les flux ne redessinent que les messages des sous-agents : en-têtes et boutons restent en
    // place (un vrai clic, appui puis relâché, ne vise jamais un élément remplacé entre-temps).
    await d.exec((id) => {
      window.__subHead = document.querySelector(`.tool.subagent[data-subagent="${id}"] .subagent-head`);
      window.__subStop = document.querySelector(`.tool.subagent[data-subagent="${id}"] [data-subagent-stop]`);
    }, c[1].id);
    await new Promise((r) => setTimeout(r, 1500));
    assert.equal(await d.exec(() => !!window.__subHead?.isConnected && !!window.__subStop?.isConnected), true, "en-tête et bouton d'arrêt stables pendant les flux");

    await clickLive(`.tool.subagent[data-subagent="${c[0].id}"] [data-subagent-stop]`);
    await until(() => stream("mike")?.aborted, "flux « mike » interrompu côté serveur");
    c = await waitCards((x) => x[0]?.status === "stopped", "sous-agent « mike » arrêté");
    assert.equal(stream("november").aborted, false, "l'autre sous-agent continue");
    assert.equal(await streaming(), true, "l'agent principal attend toujours");

    // L'agent principal reçoit « n'a pas terminé » pour l'un, le rapport de l'autre, et conclut.
    await d.waitText("#messages", "Synthèse des sous-agents", 60000);
    await idle(d);
    c = await waitCards((x) => x.length === 2 && x[1].status === "done", "sous-agent « november » terminé");
    assert.deepEqual(statuses(c), ["stopped", "done"]);
    assert.equal(stream("november").aborted, false);
    const synth = leadRequests("DÉLÈGUE LENT 30 mike");
    assert.equal(synth.length, 2, "l'agent principal reprend après les sous-agents");
    const results = synth[1].messages.filter((m) => m.role === "tool").map((m) => text(m.content));
    assert.match(results[0], /n'a pas terminé/);
    assert.ok(!results[0].includes("mike clémentine"));
    assert.ok(results[1].includes("november clémentine"));
    const final = await d.exec(() => [...document.querySelectorAll("#messages .msg.assistant:not(.nested)")].at(-1)?.innerText ?? "");
    assert.ok(final.includes("n'a pas terminé") && final.includes("november clémentine"), final);
  });

  await step(t, "refus dans un sous-agent : la délégation s'arrête, l'agent principal attend l'utilisateur", async () => {
    await newSession();
    await send("DÉLÈGUE EXÉCUTE echo refus-e2e || LENT 30 quebec");
    await waitCards((x) => x.length === 2 && x[0].status === "waiting" && x[1].status === "running", "approbation demandée pendant l'autre sous-agent");
    await until(() => stream("quebec"), "flux « quebec » démarré");

    await d.click('.tool.subagent .tool.pending [data-approve="deny"]');
    await until(() => stream("quebec")?.aborted, "l'autre sous-agent est arrêté");
    await idle(d);
    await waitCards((x) => x.length === 2 && x.every((k) => k.status === "stopped"), "sous-agents arrêtés");
    await d.waitText("#activity", "En pause : vous avez refusé une action");
    assert.equal(leadRequests("DÉLÈGUE EXÉCUTE echo refus-e2e").length, 1, "l'agent principal ne reprend pas de lui-même");
    assert.equal(subRequests("EXÉCUTE echo refus-e2e").length, 1, "commande refusée jamais relancée");
  });

  await step(t, "file d'attente : une exécution à la fois, sans blocage", async () => {
    await setMaxParallel(1);
    try {
      await newSession();
      await send("DÉLÈGUE LENT 5 oscar || LENT 5 papa");
      // L'agent principal rend sa place : un sous-agent tourne, l'autre attend son tour.
      await waitCards((x) => x.length === 2 && statuses(x).sort().join() === "queued,running", "un sous-agent en cours, l'autre en file d'attente");
      await d.waitText("#messages", "Synthèse des sous-agents", 60000);
      await idle(d);
      const c = await waitCards((x) => x.length === 2 && x.every((k) => k.status === "done"), "sous-agents terminés");
      assert.ok(c[0].report.includes("oscar clémentine") && c[1].report.includes("papa clémentine"));
      const [o, p] = [stream("oscar"), stream("papa")].sort((x, y) => x.start - y.start);
      assert.ok(!o.aborted && !p.aborted);
      assert.ok(p.start >= o.end, `le second sous-agent a démarré après la fin du premier (${p.start} ≥ ${o.end})`);
      const synth = leadRequests("DÉLÈGUE LENT 5 oscar");
      assert.equal(synth.length, 2);
      assert.ok(synth[1].at >= p.end, "synthèse après les deux sous-agents");
    } finally {
      await setMaxParallel(4);
    }
  });
});
