// Exécutions en arrière-plan : changer de conversation pendant une génération, Échap qui n'arrête
// que la conversation affichée, et file d'attente (réglage « Tâches simultanées max »).
// Le faux serveur diffuse lentement les réponses aux messages « LENT n étiquette » (n secondes).
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { requests, slowStreams } from "./mock-venice.mjs";
import { idle, launch, send as sendTo, setValue, step as stepOf } from "./harness.mjs";

let app;
let d;

before(async () => {
  app = await launch();
  d = app.d;
});

after(() => app?.close());

const step = (t, name, fn) => stepOf(t, d, name, fn);
const send = (text) => sendTo(d, text);

/** Attend (côté test) une condition sur l'état du faux serveur. */
async function until(fn, message, timeout = 15000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    if (fn()) return;
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Délai dépassé : ${message}`);
}

const stream = (label) => slowStreams.find((s) => s.label === label);

/**
 * Attend la ligne de la barre latérale dont le titre contient `title`, en cours d'exécution
 * (classe `running`) ou non ; renvoie l'identifiant de la conversation.
 */
const waitRow = (title, running, timeout = 15000) =>
  d.waitFor(
    (needle, want) => {
      const row = [...document.querySelectorAll("#conv-list .conv")].find((r) => r.querySelector(".conv-title")?.textContent.includes(needle));
      return !!row && row.classList.contains("running") === want && row.dataset.id;
    },
    { timeout, args: [title, running], message: `ligne « ${title} » ${running ? "en cours" : "terminée"}` },
  );

/** Classes de la ligne d'une conversation dans la barre latérale. */
const rowClass = (id) => d.exec((i) => document.querySelector(`#conv-list .conv[data-id="${CSS.escape(i)}"]`)?.className ?? "", id);

/** Rouvre une conversation depuis la barre latérale. */
async function open(id) {
  await d.click(`#conv-list .conv[data-id="${id}"] .conv-title`);
  await d.waitFor((i) => document.querySelector("#conv-list .conv.active")?.dataset.id === i, { args: [id], message: `conversation ${id} affichée` });
}

const streaming = () => d.exec(() => document.querySelector("#app").classList.contains("is-streaming"));

/** Nouvelle conversation : écran d'accueil, compositeur libre même si une autre tourne. */
async function newChat() {
  await d.click("#new-chat");
  await d.waitVisible(".welcome h2");
  await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur libre" });
}

test("exécutions en arrière-plan", async (t) => {
  await step(t, "changer de conversation pendant une génération", async () => {
    await d.waitFor(() => document.querySelector("#model-select").value === "zai-org-glm-5-1", { message: "modèle par défaut" });
    await send("LENT 10 alpha");
    await d.waitText("#messages", "Début de la réponse lente");
    const alpha = await waitRow("LENT 10 alpha", true);

    // Nouvelle conversation pendant que la première génère : plus de refus « arrêtez d'abord ».
    await newChat();
    await send("Question rapide bravo");
    await d.waitText("#messages", "pamplemousse");
    await idle(d);
    // La seconde réponse est arrivée alors que la première diffuse toujours.
    assert.equal(stream("alpha")?.end, 0, "la réponse lente est toujours en cours");
    assert.match(await rowClass(alpha), /\brunning\b/, "badge d'exécution sur la conversation en arrière-plan");
    assert.doesNotMatch(await rowClass(await waitRow("Question rapide bravo", false)), /\brunning\b/);
    const shown = await d.text("#messages");
    assert.ok(!shown.includes("réponse lente"), "le flux en arrière-plan ne s'affiche pas dans la conversation courante");
    await d.waitText("#activity", "Terminé");

    // Fin en arrière-plan : notification, badge retiré.
    await d.waitFor(() => !document.querySelector("#toast").hidden && document.querySelector("#toast").textContent.includes("LENT 10 alpha"), {
      timeout: 40000,
      message: "notification de fin en arrière-plan",
    });
    await waitRow("LENT 10 alpha", false);
    assert.equal(stream("alpha").aborted, false);
    assert.ok(!(await d.text("#messages")).includes("réponse lente"), "toujours rien dans la conversation affichée");

    // Réponse complète enregistrée sur le disque…
    const saved = JSON.parse(readFileSync(join(app.dirs.data, "conversations", `${alpha}.json`), "utf8"));
    const last = saved.messages.at(-1);
    assert.equal(last.role, "assistant");
    assert.ok(last.content.endsWith("Fin de la réponse lente : alpha clémentine."), last.content);
    assert.ok(!last.cancelled && !last.error, "réponse ni annulée ni en erreur");

    // … et affichée à la réouverture.
    await open(alpha);
    await d.waitText("#messages", "Fin de la réponse lente : alpha clémentine.");
    assert.ok(!(await d.text("#messages")).includes("pamplemousse"), "pas de mélange entre les conversations");
    assert.equal(await streaming(), false);
  });

  await step(t, "Échap n'arrête que la conversation affichée", async () => {
    await newChat();
    await send("LENT 12 charlie");
    await d.waitText("#messages", "Début de la réponse lente");
    const charlie = await waitRow("LENT 12 charlie", true);

    await newChat();
    await send("LENT 12 delta");
    await d.waitText("#messages", "Début de la réponse lente (delta)");
    const delta = await waitRow("LENT 12 delta", true);

    await d.pressKeys(""); // Échap
    await idle(d);
    await d.waitText("#activity", "Arrêté");
    await waitRow("LENT 12 delta", false);
    // L'autre exécution continue.
    assert.match(await rowClass(charlie), /\brunning\b/, "la conversation en arrière-plan tourne toujours");
    assert.equal(stream("charlie")?.end, 0, "flux de la conversation en arrière-plan non interrompu");
    // La requête arrêtée est bien coupée côté serveur.
    await until(() => stream("delta")?.aborted, "requête « delta » interrompue côté serveur");
    assert.ok(!(await d.text("#messages")).includes("Fin de la réponse lente : delta"), "réponse arrêtée incomplète");

    await waitRow("LENT 12 charlie", false, 40000);
    assert.equal(stream("charlie").aborted, false);
    await open(charlie);
    await d.waitText("#messages", "Fin de la réponse lente : charlie clémentine.");
    await d.waitText("#activity", "Terminé");
    await open(delta);
    assert.ok(!(await d.text("#messages")).includes("Fin de la réponse lente : delta"));
  });

  await step(t, "file d'attente au-delà du nombre de tâches simultanées", async () => {
    await d.click("#open-settings");
    await d.waitFor(() => document.querySelector("#settings").open, { message: "réglages ouverts" });
    await d.click('.settings-tabs [data-tab="code"]');
    await d.waitVisible("#s-max-parallel");
    assert.equal(await d.exec(() => document.querySelector("#s-max-parallel").value), "4", "4 tâches simultanées par défaut");
    await setValue(d, "#s-max-parallel", "1", "input");
    await d.click("#settings-save");
    await d.waitFor(() => !document.querySelector("#settings").open, { message: "réglages enregistrés" });
    assert.equal(JSON.parse(readFileSync(join(app.dirs.config, "settings.json"), "utf8")).maxParallelRuns, 1, "réglage enregistré");

    await newChat();
    await send("LENT 8 echo");
    await d.waitText("#messages", "Début de la réponse lente");
    const echo = await waitRow("LENT 8 echo", true);

    await newChat();
    await send("LENT 2 foxtrot");
    await d.waitText("#activity", "En file d'attente");
    await d.waitText("#activity", "max 1");
    await waitRow("LENT 2 foxtrot", true);
    // En attente : aucune requête envoyée, le message de l'utilisateur est affiché.
    assert.ok(!requests.some((r) => JSON.stringify(r.messages ?? []).includes("LENT 2 foxtrot")), "aucune requête tant que la tâche attend");
    assert.equal(stream("echo")?.end, 0, "la première tâche tourne toujours");
    await d.waitText("#messages", "LENT 2 foxtrot");
    assert.ok(!(await d.text("#messages")).includes("Début de la réponse lente"));
    assert.equal(await streaming(), true, "la tâche en attente peut être arrêtée");

    // Démarre dès que la première se termine, puis se termine à son tour.
    await d.waitText("#messages", "Fin de la réponse lente : foxtrot clémentine.", 40000);
    await idle(d);
    await d.waitText("#activity", "Terminé");
    const [e, f] = [stream("echo"), stream("foxtrot")];
    assert.ok(e.end > 0 && !e.aborted, "première tâche terminée normalement");
    assert.ok(f.start >= e.end, `la seconde a démarré après la fin de la première (${f.start} ≥ ${e.end})`);
    assert.doesNotMatch(await rowClass(echo), /\brunning\b/);
    await open(echo);
    await d.waitText("#messages", "Fin de la réponse lente : echo clémentine.");
  });
});
