// Tâches parallèles dans une même conversation : envoyer pendant une exécution démarre une tâche
// (bloc du fil, contexte isolé), Échap et le bouton d'arrêt du bloc ne visent qu'une exécution,
// le panneau des tâches liste chaque exécution.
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
const ESCAPE = "";

/** Attend (côté test) une condition ; renvoie sa valeur. */
async function until(fn, message, timeout = 15000) {
  const end = Date.now() + timeout;
  let last;
  while (Date.now() < end) {
    try {
      last = fn();
      if (last) return last;
    } catch (e) {
      last = e;
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Délai dépassé : ${message} (dernier résultat : ${last})`);
}

const stream = (label) => slowStreams.find((s) => s.label === label);
const streaming = () => d.exec(() => document.querySelector("#app").classList.contains("is-streaming"));

/** Requêtes de chat reçues par le faux serveur dont l'historique contient `needle`. */
const chatsWith = (needle) => requests.filter((r) => !r.path && Array.isArray(r.messages) && JSON.stringify(r.messages).includes(needle));

/** Conversation enregistrée sur le disque, une fois `ok(conv)` vérifiée. */
const saved = (id, ok, message) =>
  until(() => {
    const conv = JSON.parse(readFileSync(join(app.dirs.data, "conversations", `${id}.json`), "utf8"));
    return ok(conv) && conv;
  }, message, 30000);

/** Chaque tâche (et le fil principal) forme un seul bloc contigu de messages. */
function contiguous(messages) {
  const seen = new Set();
  let prev;
  for (const m of messages) {
    const k = m.taskId ?? "";
    if (k === prev) continue;
    if (seen.has(k)) return false;
    seen.add(k);
    prev = k;
  }
  return true;
}

/** Statut affiché dans l'en-tête du bloc d'une tâche. */
const headStatus = (taskId) =>
  d.exec((id) => document.querySelector(`.task-block[data-task="${CSS.escape(id)}"] .task-block-head`)?.dataset.status ?? "", taskId);

const waitHead = (taskId, status, timeout = 15000) =>
  d.waitFor(
    (id, s) => document.querySelector(`.task-block[data-task="${CSS.escape(id)}"] .task-block-head`)?.dataset.status === s,
    { timeout, args: [taskId, status], message: `tâche ${taskId} : ${status}` },
  );

/** Identifiant du bloc de tâche dont le texte contient `needle`. */
const taskOf = (needle) =>
  d.waitFor(
    (n) => [...document.querySelectorAll(".task-block")].find((b) => b.innerText.includes(n))?.dataset.task,
    { args: [needle], message: `bloc de tâche « ${needle} »` },
  );

/** Tâche sélectionnée (mise en évidence dans le fil), "" si aucune. */
const selectedTask = () => d.exec(() => [...document.querySelectorAll(".task-block.selected")].map((b) => b.dataset.task).join(","));

const currentId = () => d.waitFor(() => document.querySelector("#conv-list .conv.active")?.dataset.id, { message: "conversation affichée" });

async function newChat() {
  await d.click("#new-chat");
  await d.waitVisible(".welcome h2");
  await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur libre" });
}

test("tâches parallèles dans une conversation", async (t) => {
  await step(t, "une question envoyée pendant une exécution devient une tâche isolée", async () => {
    await d.waitFor(() => document.querySelector("#model-select").value === "zai-org-glm-5-1", { message: "modèle par défaut" });
    await send("LENT 16 alpha");
    await d.waitText("#messages", "Début de la réponse lente (alpha)");
    const conv = await currentId();

    // Compositeur vide pendant l'exécution : le bouton arrête ; avec un brouillon, il envoie.
    assert.equal(await streaming(), true, "compositeur vide : bouton d'arrêt");
    await d.type("#input", "LENT 8 beta");
    await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "brouillon : plus de bouton d'arrêt" });
    await setValue(d, "#input", "", "input");
    await d.waitFor(() => document.querySelector("#app").classList.contains("is-streaming"), { message: "brouillon effacé : bouton d'arrêt" });
    await d.type("#input", "LENT 8 beta");
    await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "brouillon : envoi" });
    await d.click("#send-btn");

    const task = await d.waitFor(
      () => {
        const head = document.querySelector(".task-block .task-block-head");
        return head?.dataset.status === "running" && head.closest(".task-block").dataset.task;
      },
      { message: "bloc de tâche en cours" },
    );
    await d.waitText(`.task-block[data-task="${task}"]`, "Début de la réponse lente (beta)");
    assert.equal(stream("alpha")?.end, 0, "la première exécution diffuse toujours");
    await d.waitFor(() => document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur vidé : bouton d'arrêt" });

    // Panneau des tâches : une ligne par exécution, la tâche titrée « conversation › tâche ».
    await d.click("#tasks-btn");
    const rows = await d.waitFor(
      () => {
        const r = [...document.querySelectorAll("#tasks-panel .task-row")];
        return r.length === 2 && r.map((x) => ({ run: x.dataset.run, title: x.querySelector(".task-title")?.textContent ?? "" }));
      },
      { message: "deux lignes dans le panneau des tâches" },
    );
    assert.notEqual(rows[0].run, rows[1].run, "une ligne par exécution");
    assert.deepEqual(rows.map((r) => r.title).sort(), ["LENT 16 alpha", "LENT 16 alpha › LENT 8 beta"]);
    await d.click("#tasks-btn");
    await d.waitFor(() => document.querySelector("#tasks-panel").hidden, { message: "panneau des tâches fermé" });

    // La tâche se termine pendant que le fil principal continue.
    await d.waitText(`.task-block[data-task="${task}"]`, "Fin de la réponse lente : beta clémentine.", 30000);
    await waitHead(task, "done");
    assert.equal(stream("alpha").end, 0, "le fil principal diffuse toujours");
    assert.equal(stream("beta").aborted, false);
    assert.equal(await streaming(), true, "le fil principal tourne toujours");

    await d.waitText("#messages", "Fin de la réponse lente : alpha clémentine.", 40000);
    await idle(d);
    assert.equal(stream("alpha").aborted, false);
    assert.equal(await headStatus(task), "done");
    assert.equal(await d.exec(() => document.querySelectorAll("[data-task-stop]").length), 0, "plus de bouton d'arrêt de tâche");
    // Réponse principale hors de tout bloc, réponse de la tâche dans son bloc.
    const where = await d.exec(() =>
      ["alpha", "beta"].map((l) => {
        const msg = [...document.querySelectorAll(".msg.assistant")].find((m) => m.innerText.includes(`Fin de la réponse lente : ${l} clémentine.`));
        return msg ? msg.closest(".task-block")?.dataset.task ?? "" : null;
      }),
    );
    assert.deepEqual(where, ["", task]);

    // Contexte isolé : la tâche n'a pas vu la question (ni la réponse partielle) du fil principal.
    const beta = chatsWith("LENT 8 beta");
    assert.equal(beta.length, 1, "une requête pour la tâche");
    const betaText = JSON.stringify(beta[0].messages);
    assert.ok(!betaText.includes("LENT 16 alpha"), "la tâche ne voit pas la question du fil principal");
    assert.ok(!betaText.includes("réponse lente (alpha)"), "la tâche ne voit pas la réponse partielle du fil principal");
    assert.equal(beta[0].messages.filter((m) => m.role === "user").length, 1);
    const alpha = chatsWith("LENT 16 alpha");
    assert.equal(alpha.length, 1, "une requête pour le fil principal");
    assert.ok(!JSON.stringify(alpha[0].messages).includes("LENT 8 beta"), "le fil principal ne voit pas la tâche");

    // Enregistrement : la tâche, son statut, ses messages contigus marqués de son identifiant.
    const c = await saved(conv, (x) => x.tasks?.[0]?.status === "done" && x.messages.length === 4, "tâche enregistrée « done »");
    assert.equal(c.tasks.length, 1);
    assert.equal(c.tasks[0].id, task);
    assert.equal(c.tasks[0].title, "LENT 8 beta");
    assert.deepEqual(
      c.messages.map((m) => [m.role, m.taskId ?? ""]),
      [
        ["user", ""],
        ["assistant", ""],
        ["user", task],
        ["assistant", task],
      ],
    );
    assert.ok(contiguous(c.messages), "blocs contigus");
    assert.ok(c.messages[1].content.endsWith("alpha clémentine."), c.messages[1].content);
    assert.ok(c.messages[3].content.endsWith("beta clémentine."), c.messages[3].content);
    assert.ok(c.messages.every((m) => !m.cancelled && !m.error), "ni annulation ni erreur");
  });

  await step(t, "Échap et l'arrêt d'un bloc ne visent qu'une exécution", async () => {
    await newChat();
    await send("LENT 30 golf");
    await d.waitText("#messages", "Début de la réponse lente (golf)");
    const conv = await currentId();

    // Par défaut, la tâche la plus récente est suivie : Échap l'arrête, le fil principal continue.
    await send("LENT 30 hotel");
    const hotel = await taskOf("LENT 30 hotel");
    await d.waitText(`.task-block[data-task="${hotel}"]`, "Début de la réponse lente (hotel)");
    await waitHead(hotel, "running");
    assert.equal(await selectedTask(), hotel, "nouvelle tâche sélectionnée");
    await d.pressKeys(ESCAPE);
    await until(() => stream("hotel")?.aborted, "requête « hotel » interrompue côté serveur");
    await waitHead(hotel, "stopped");
    assert.equal(stream("golf").end, 0, "le fil principal n'est pas interrompu");
    assert.equal(await streaming(), true, "le fil principal tourne toujours");

    // Clic dans le fil principal : il devient suivi, Échap l'arrête et pas la tâche.
    await send("LENT 30 india");
    const india = await taskOf("LENT 30 india");
    assert.notEqual(india, hotel);
    await d.waitText(`.task-block[data-task="${india}"]`, "Début de la réponse lente (india)");
    await d.waitFor((id) => document.querySelector(".task-block.selected")?.dataset.task === id, { args: [india], message: "nouvelle tâche sélectionnée" });
    await d.click(".thread > .msg.user .bubble");
    await d.waitFor(() => !document.querySelector(".task-block.selected"), { message: "fil principal sélectionné" });
    await d.pressKeys(ESCAPE);
    await until(() => stream("golf")?.aborted, "requête « golf » interrompue côté serveur");
    assert.equal(stream("india").end, 0, "la tâche n'est pas interrompue");
    assert.equal(await headStatus(india), "running");

    // Bouton d'arrêt du bloc : arrête cette tâche.
    await d.click(`.task-block[data-task="${india}"] [data-task-stop]`);
    await until(() => stream("india")?.aborted, "requête « india » interrompue côté serveur");
    await waitHead(india, "stopped");
    await idle(d);
    assert.equal(await headStatus(hotel), "stopped");
    const text = await d.text("#messages");
    for (const l of ["golf", "hotel", "india"]) assert.ok(!text.includes(`Fin de la réponse lente : ${l}`), `réponse « ${l} » incomplète`);

    const c = await saved(conv, (x) => x.tasks?.length === 2 && x.tasks.every((k) => k.status === "stopped"), "tâches enregistrées « stopped »");
    assert.deepEqual(
      c.tasks.map((k) => k.id),
      [hotel, india],
    );
    assert.ok(contiguous(c.messages), "blocs contigus");
    assert.deepEqual(
      c.messages.map((m) => m.taskId ?? ""),
      ["", "", hotel, hotel, india, india],
    );

    // Réouverture depuis le disque : la première conversation garde son bloc de tâche terminé.
    const first = await d.exec(() => [...document.querySelectorAll("#conv-list .conv")].find((r) => r.querySelector(".conv-title")?.textContent.includes("LENT 16 alpha"))?.dataset.id);
    assert.ok(first, "première conversation dans la barre latérale");
    await d.click(`#conv-list .conv[data-id="${first}"] .conv-title`);
    await d.waitFor((i) => document.querySelector("#conv-list .conv.active")?.dataset.id === i, { args: [first], message: "première conversation affichée" });
    await d.waitText(".task-block", "Fin de la réponse lente : beta clémentine.");
    assert.equal(await d.exec(() => document.querySelectorAll(".task-block").length), 1);
    assert.equal(await d.exec(() => document.querySelector(".task-block-head")?.dataset.status), "done");
    assert.equal(await d.exec(() => document.querySelectorAll("[data-task-stop], .task-block.selected").length), 0);
  });
});
