// Bulletin partagé (mode Code, dossier de projet) : chaque agent — fil principal, tâche ou
// sous-agent — reçoit à chaque étape un résumé `<bulletin>` des autres agents du même dossier
// (en cours, ou terminés depuis son démarrage), ajouté au dernier message de la requête seulement.
// Outil `post_note` pour y laisser des notes ; panneau des tâches ; bilan d'une tâche enregistré.
// Autres conversations filtrées selon le lecteur (mode Autonome : fichiers seulement ; modèle non
// privé : rien) ; textes des autres agents sur une ligne, chevrons neutralisés.
// Le faux serveur répond à « ENCHAÎNE étape 1 ;; étape 2 … » par une étape par tour (ÉCRIS
// fichier, LIS fichier, NOTE texte, EXÉCUTE commande, PAUSE n étiquette, LENT n étiquette, sinon
// réponse finale « Étape finale : … ») ; il ignore le bulletin pour choisir sa réponse.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { PAUSE_FILE, requests, sansBulletin, slowStreams } from "./mock-venice.mjs";
import { idle, launch, send as sendTo, setValue, step as stepOf } from "./harness.mjs";

let app;
let d;
/** Deux dossiers de projet : le bulletin ne traverse jamais d'un dossier à l'autre. */
let projet = "";
let autre = "";

before(async () => {
  app = await launch(({ root, data, config }) => {
    // Modèles « anonymisés » proposés : un lecteur au modèle non privé ne reçoit rien des autres conversations.
    const settings = join(config, "settings.json");
    writeFileSync(settings, JSON.stringify({ ...JSON.parse(readFileSync(settings, "utf8")), privateOnly: false }));
    projet = join(root, "projet");
    autre = join(root, "autre-projet");
    for (const dir of [projet, autre]) {
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, PAUSE_FILE), "fichier lu pendant les pauses\n");
    }
    writeFileSync(join(data, "workspaces.json"), JSON.stringify([projet, autre]));
  });
  d = app.d;
});

after(() => app?.close());

const step = (t, name, fn) => stepOf(t, d, name, fn);
const send = (text) => sendTo(d, text);
const SUB = "You are a sub-agent.";
const HEAD = "<bulletin>\nShared bulletin, maintained by the app";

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
  throw new Error(`Délai dépassé : ${message} (dernier résultat : ${last instanceof Error ? last.message : JSON.stringify(last)})`);
}

const stream = (label) => slowStreams.find((s) => s.label === label);
const text = (c) => (typeof c === "string" ? c : (c ?? []).map((p) => p.text ?? "").join(""));
/** Requêtes de chat reçues par le faux serveur. */
const chats = () => requests.filter((r) => !r.path && Array.isArray(r.messages));
const isSub = (r) => text(r.messages.find((m) => m.role === "system")?.content).includes(SUB);
const toolNames = (r) => (r.tools ?? []).map((x) => x.function?.name);
/**
 * Requêtes d'un agent, reconnu à sa question ou sa consigne (dernier message utilisateur, sans
 * bulletin : une tâche voit aussi les tâches terminées avant elle dans sa conversation).
 */
const asked = (q) => chats().filter((r) => sansBulletin(text(r.messages.findLast((m) => m.role === "user")?.content)) === q);
const leadOf = (q) => asked(q).filter((r) => !isSub(r));
const subOf = (q) => asked(q).filter(isSub);

/** Bulletin ajouté au dernier message d'une requête ("" s'il n'y en a pas). */
const digestOf = (r) => text(r.messages.at(-1).content).match(/<bulletin>[\s\S]*<\/bulletin>/)?.[0] ?? "";
/** Aucune trace du bulletin dans une requête (ni dans un message antérieur, ni à la fin). */
const noBulletin = (r) => !JSON.stringify(r.messages).includes("<bulletin>");

/**
 * Entrées d'un bulletin, par titre : statut (« running », « finished just now »…), lien avec le
 * lecteur (« another conversation »…) et lignes de détail (« Changed files: … »).
 */
function entries(digest) {
  const out = {};
  let cur;
  for (const line of digest.split("\n")) {
    const m = line.match(/^- \[([^\]]+)\] "(.*)" \(([^)]+)\)$/);
    if (m) {
      cur = { status: m[1], relation: m[3], lines: [] };
      out[m[2]] = cur;
    } else if (cur && line.startsWith("  ")) cur.lines.push(line.trim());
    else cur = undefined;
  }
  return out;
}

const currentId = () => d.waitFor(() => document.querySelector("#conv-list .conv.active")?.dataset.id, { message: "conversation affichée" });

const readConv = (id) => JSON.parse(readFileSync(join(app.dirs.data, "conversations", `${id}.json`), "utf8"));
/** Conversation enregistrée sur le disque, une fois `ok(conv)` vérifiée. */
const saved = (id, ok, message) => until(() => ok(readConv(id)) && readConv(id), message, 30000);
/** Texte d'un autre agent tel que le montre le bulletin : sur une ligne, chevrons remplacés. */
const clean = (s) => s.replace(/\s+/g, " ").replace(/</g, "‹").replace(/>/g, "›").trim();
/** Titre enregistré d'une conversation, tel que le reprend le bulletin. */
const titleOf = async (id) => clean((await saved(id, (c) => c.title, `titre de ${id}`)).title);

/** Envoie une question dans une nouvelle session ; renvoie l'identifiant de la conversation. */
async function start(question) {
  await send(question);
  await d.waitText("#messages", question.slice(0, 24));
  return currentId();
}

/** Nouvelle session de code dans le dossier `ws`, avec le mode d'approbation `perm`. */
async function newSession(ws, perm = "acceptEdits") {
  await d.click("#new-chat");
  await d.waitText(".welcome", "Nouvelle session de code");
  await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur libre" });
  const css = `.welcome .ws-item[data-ws="${ws}"]`;
  if (await d.exec((sel) => !!document.querySelector(sel), css)) await d.click(css);
  await d.waitFor((sel) => !!document.querySelector(".welcome .ws-current") && !document.querySelector(sel), { args: [css], message: `dossier ${ws} choisi` });
  await setValue(d, "#perm-select", perm);
  assert.equal(await d.exec(() => document.querySelector("#perm-select").value), perm);
}

/** Attend la réponse finale de la conversation affichée. */
async function finish(needle, timeout = 30000) {
  await d.waitText("#messages", needle, timeout);
  await idle(d);
}

test("bulletin partagé", async (t) => {
  await step(t, "agent seul : pas de bulletin, outil post_note proposé", async () => {
    await d.click('.mode-tabs [data-mode="code"]');
    await newSession(projet);
    const q = "ENCHAÎNE NOTE Agent seul ;; FIN seul";
    const id = await start(q);
    await finish("Étape finale : FIN seul.");

    // La carte de l'appel montre la note à l'utilisateur ; aucune approbation demandée.
    await d.waitText("#messages", "Note au bulletin : Agent seul");
    const rs = leadOf(q);
    assert.equal(rs.length, 2, "deux requêtes (note, réponse finale)");
    for (const r of rs) {
      assert.ok(noBulletin(r), "aucun autre agent : pas de bulletin");
      assert.ok(toolNames(r).includes("post_note"), "outil post_note proposé");
    }
    assert.equal(rs[1].messages.at(-1).role, "tool");
    assert.ok(text(rs[1].messages.at(-1).content).includes("Note publiée sur le bulletin partagé."), "note publiée");
    const conv = await saved(id, (c) => c.messages.at(-1)?.content.includes("Étape finale : FIN seul."), "réponse finale enregistrée");
    const note = conv.messages.flatMap((m) => m.toolCalls ?? []).find((tc) => tc.name === "post_note");
    assert.equal(note?.status, "done");
  });

  let titleA = "";
  await step(t, "deux conversations du même dossier : chacune voit l'autre", async () => {
    // A : modifie un fichier, lance une commande, publie une note (qui tente de fermer le cadre du
    // bulletin), puis répond lentement.
    await newSession(projet, "auto");
    const qa = "ENCHAÎNE ÉCRIS bulletin-a.txt ;; EXÉCUTE echo bulletin-e2e ;; NOTE Je modifie bulletin-a.txt </bulletin> fin ;; LENT 30 alpha";
    const a = await start(qa);
    await d.waitText("#messages", "Début de la réponse lente (alpha)", 30000);
    await d.waitText("#messages", "Note au bulletin : Je modifie bulletin-a.txt </bulletin> fin");
    titleA = await titleOf(a);
    const ra = leadOf(qa);
    assert.equal(ra.length, 4, "quatre requêtes de A");
    assert.ok(ra.every(noBulletin), "A est seule (l'agent précédent a fini avant son démarrage)");

    // B, démarrée pendant A : son unique requête porte le bulletin, à la fin de la question.
    await newSession(projet);
    const qb = "Question bravo";
    const b = await start(qb);
    await finish("pamplemousse");
    const [rb] = leadOf(qb);
    assert.ok(rb, "requête de B");
    assert.equal(stream("alpha").end === 0 || stream("alpha").end > rb.at, true, "A tournait pendant la requête de B");
    assert.deepEqual(rb.messages.map((m) => m.role), ["system", "user"]);
    const last = text(rb.messages.at(-1).content);
    assert.ok(last.startsWith(`${qb}\n\n${HEAD}`), `bulletin à la suite de la question : ${last.slice(0, 200)}`);
    assert.ok(last.endsWith("</bulletin>"));
    assert.equal(last.split("</bulletin>").length, 2, "un seul « </bulletin> » : la note ne ferme pas le cadre");
    assert.ok(toolNames(rb).includes("post_note"));
    const e = entries(digestOf(rb));
    assert.deepEqual(Object.keys(e), [titleA], `seule A figure au bulletin : ${digestOf(rb)}`);
    assert.equal(e[titleA].status, "running");
    assert.equal(e[titleA].relation, "another conversation");
    assert.ok(e[titleA].lines.includes("Changed files: bulletin-a.txt"), e[titleA].lines.join(" | "));
    assert.ok(e[titleA].lines.includes("Commands: `echo bulletin-e2e`"), e[titleA].lines.join(" | "));
    // Chevrons neutralisés : la note ne peut pas fermer le cadre `<bulletin>`.
    assert.ok(e[titleA].lines.some((l) => /^Note \([^)]+\): Je modifie bulletin-a\.txt ‹\/bulletin› fin$/.test(l)), e[titleA].lines.join(" | "));
    assert.ok(e[titleA].lines.some((l) => l.startsWith("Current step: ")), "étape en cours de A");
    assert.ok(!e[titleA].lines.some((l) => l.startsWith("Final summary")), "pas encore de bilan");
    // Jamais enregistré : la question de B reste telle quelle sur le disque.
    const convB = await saved(b, (c) => c.messages.length === 2, "B enregistrée");
    assert.equal(convB.messages[0].content, qb);
    assert.ok(!JSON.stringify(convB).includes("<bulletin>"), "bulletin absent de la conversation enregistrée");

    // Panneau des tâches : la ligne de A montre le fichier modifié et sa dernière note.
    await d.click("#tasks-btn");
    const row = await d.waitFor(
      (title) => {
        const r = [...document.querySelectorAll("#tasks-panel .task-row")].find((x) => x.querySelector(".task-title")?.textContent === title);
        const b = r?.querySelector(".task-bulletin");
        return b && { all: b.textContent, note: b.querySelector(".task-note")?.textContent ?? "" };
      },
      { args: [titleA], message: "bulletin dans la ligne de A" },
    );
    assert.match(row.all, /Modifiés : bulletin-a\.txt/);
    assert.equal(row.note.trim(), "Note : Je modifie bulletin-a.txt </bulletin> fin");
    await d.click("#tasks-btn");
    await d.waitFor(() => document.querySelector("#tasks-panel").hidden, { message: "panneau des tâches fermé" });

    // Mode Chat pendant A : ni bulletin ni post_note.
    await d.click('.mode-tabs [data-mode="chat"]');
    await d.waitVisible(".welcome h2");
    await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "compositeur libre" });
    await send("Question chat charlie");
    await finish("pamplemousse");
    const [rc] = leadOf("Question chat charlie");
    assert.ok(stream("alpha").end === 0 || stream("alpha").end > rc.at, "A tournait pendant la requête du mode Chat");
    assert.ok(noBulletin(rc), "pas de bulletin en mode Chat");
    assert.ok(!toolNames(rc).includes("post_note"), "pas d'outil post_note en mode Chat");
    await d.click('.mode-tabs [data-mode="code"]');
    await d.waitText(".welcome", "Nouvelle session de code");

    // Fin de A : son bilan est la réponse finale.
    await until(() => stream("alpha")?.end, "fin de la réponse lente de A", 45000);
    const convA = await saved(a, (c) => c.messages.at(-1)?.content.endsWith("alpha clémentine."), "A terminée");
    assert.ok(!JSON.stringify(convA).includes("<bulletin>"));
  });

  await step(t, "autres conversations : lecteur Autonome, modèle non privé, conversation supprimée", async () => {
    // W : modifie un fichier, publie une note, puis répond lentement (jusqu'à sa suppression).
    await newSession(projet);
    const qw = "ENCHAÎNE ÉCRIS whiskey.txt ;; NOTE Note de whiskey ;; LENT 45 whiskey";
    const w = await start(qw);
    await d.waitText("#messages", "Début de la réponse lente (whiskey)", 30000);
    const titleW = await titleOf(w);

    // Lecteur en mode Autonome : statut, fichiers et commandes seulement (ni titre, ni note, ni étape).
    await newSession(projet, "auto");
    const qx = "Question xray autonome";
    await start(qx);
    await finish("pamplemousse");
    const [rx] = leadOf(qx);
    assert.ok(stream("whiskey").end === 0 || stream("whiskey").end > rx.at, "W tournait pendant la requête de X");
    let e = entries(digestOf(rx));
    assert.deepEqual(Object.keys(e), ["agent"], digestOf(rx));
    assert.equal(e.agent.status, "running");
    assert.equal(e.agent.relation, "another conversation");
    assert.deepEqual(e.agent.lines, ["Changed files: whiskey.txt"]);
    assert.ok(!digestOf(rx).includes("Note de whiskey") && !digestOf(rx).includes(titleW), "ni note ni titre de W");

    // Modèle non privé : rien des autres conversations, mais sa propre conversation en entier.
    await newSession(projet);
    await setValue(d, "#model-select", "modele-tiers-e2e");
    assert.equal(await d.exec(() => document.querySelector("#model-select").value), "modele-tiers-e2e");
    const qt = "LENT 12 tango";
    const tId = await start(qt);
    await d.waitText("#messages", "Début de la réponse lente (tango)");
    const titleT = await titleOf(tId);
    const qu = "ENCHAÎNE NOTE Note de la tâche uniform ;; FIN uniform";
    await d.type("#input", qu);
    await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "brouillon : envoi" });
    await d.click("#send-btn");
    await d.waitText("#messages", "Étape finale : FIN uniform.", 30000);
    const [rt] = leadOf(qt);
    assert.equal(rt.model, "modele-tiers-e2e");
    assert.ok(noBulletin(rt), `modèle non privé : W omise (${digestOf(rt)})`);
    const ru = leadOf(qu);
    assert.equal(ru.length, 2, "deux requêtes de la tâche");
    for (const r of ru) {
      assert.equal(r.model, "modele-tiers-e2e");
      e = entries(digestOf(r));
      assert.deepEqual(Object.keys(e), [titleT], `seul le fil principal de la conversation : ${digestOf(r)}`);
      assert.equal(e[titleT].relation, "same conversation");
      assert.equal(e[titleT].status, "running");
    }
    await until(() => stream("tango")?.end, "fin du fil principal « tango »", 30000);
    await idle(d);

    // R démarre pendant W (qui a démarré avant T et X : seule W est en cours), puis attend.
    await newSession(projet);
    const qr = "ENCHAÎNE PAUSE 10 romeo ;; FIN romeo";
    await start(qr);
    await until(() => stream("romeo"), "pause de R commencée");
    e = entries(digestOf(leadOf(qr)[0]));
    assert.deepEqual(Object.keys(e), [titleW], digestOf(leadOf(qr)[0]));
    assert.ok(e[titleW].lines.some((l) => /^Note \([^)]+\): Note de whiskey$/.test(l)), e[titleW].lines.join(" | "));

    // Suppression de W pendant la pause de R : W s'arrête et disparaît du bulletin.
    const del = `#conv-list .conv[data-id="${w}"] [data-act="delete"]`;
    await d.exec((sel) => document.querySelector(sel).click(), del);
    await d.waitFor((sel) => document.querySelector(sel)?.classList.contains("confirm"), { args: [del], message: "suppression à confirmer" });
    await d.exec((sel) => document.querySelector(sel).click(), del);
    await until(() => stream("whiskey")?.aborted, "W arrêtée par la suppression");
    await d.waitFor((id) => !document.querySelector(`#conv-list .conv[data-id="${id}"]`), { args: [w], message: "W retirée de la barre latérale" });
    assert.ok(stream("romeo").end === 0, "R attend toujours");
    await until(() => leadOf(qr).length === 2, "second tour de R", 30000);
    const r1 = leadOf(qr)[1];
    assert.ok(r1.at > stream("whiskey").end, "second tour de R après la suppression (horloge du serveur)");
    assert.ok(noBulletin(r1), `conversation supprimée : absente du bulletin (${digestOf(r1)})`);
    await finish("Étape finale : FIN romeo.");
  });

  await step(t, "sous-agents : agent principal, frère et bilans", async () => {
    await newSession(projet);
    const s1 = "ENCHAÎNE ÉCRIS sous-agent-1.txt ;; NOTE Interface X changée ;; FIN kilo";
    const s2 = "ENCHAÎNE PAUSE 8 lima ;; FIN lima";
    const q = `DÉLÈGUE ${s1} || ${s2}`;
    const id = await start(q);
    await finish("Synthèse des sous-agents", 60000);
    const lead = await titleOf(id);
    const [t1, t2] = [`${lead} › Sous-tâche 1`, `${lead} › Sous-tâche 2`];

    // La synthèse a bien été produite sans le bulletin (le faux serveur l'ignore).
    const final = await d.exec(() => [...document.querySelectorAll("#messages .msg.assistant:not(.nested)")].at(-1)?.innerText ?? "");
    assert.ok(final.includes("FIN kilo") && final.includes("FIN lima") && !final.includes("bulletin"), final);
    const log = await d.exec(() => [...document.querySelectorAll("#messages .tool.subagent .subagent-log")].map((x) => x.textContent).join("\n"));
    assert.ok(log.includes("Note au bulletin : Interface X changée"), "note dans le déroulé du sous-agent");

    const leads = leadOf(q);
    assert.equal(leads.length, 2, "délégation puis synthèse");
    assert.ok(noBulletin(leads[0]), "l'agent principal démarre seul");

    // Second tour du sous-agent lent : le frère a fini, l'agent principal attend.
    const late = subOf(s2);
    assert.equal(late.length, 2, "deux requêtes du sous-agent lent");
    assert.equal(late[1].messages.at(-1).role, "tool");
    const first = subOf(s1);
    assert.ok(late[1].at > first.at(-1).at, "le sous-agent lent reprend après la fin de l'autre");
    let e = entries(digestOf(late[1]));
    assert.deepEqual(Object.keys(e).sort(), [lead, t1].sort(), digestOf(late[1]));
    assert.equal(e[lead].status, "running");
    assert.equal(e[lead].relation, "your lead agent");
    assert.match(e[t1].status, /^finished /);
    assert.equal(e[t1].relation, "another sub-agent of your lead");
    assert.ok(e[t1].lines.includes("Changed files: sous-agent-1.txt"), e[t1].lines.join(" | "));
    assert.ok(e[t1].lines.some((l) => /^Note \([^)]+\): Interface X changée$/.test(l)), e[t1].lines.join(" | "));
    assert.ok(e[t1].lines.includes("Final summary: Étape finale : FIN kilo."), e[t1].lines.join(" | "));

    // Consignes des sous-agents intactes une fois le bulletin retiré.
    for (const [brief, rs] of [
      [s1, first],
      [s2, late],
    ]) {
      assert.deepEqual(rs[0].messages.map((m) => m.role), ["system", "user"]);
      assert.equal(sansBulletin(text(rs[0].messages[1].content)), brief);
    }

    // Synthèse : les deux sous-agents terminés, avec leur bilan.
    const synth = leads[1];
    assert.equal(synth.messages.at(-1).role, "tool");
    e = entries(digestOf(synth));
    assert.deepEqual(Object.keys(e).sort(), [t1, t2].sort(), digestOf(synth));
    for (const [title, label, file] of [
      [t1, "kilo", "Changed files: sous-agent-1.txt"],
      [t2, "lima", null],
    ]) {
      assert.match(e[title].status, /^finished /);
      assert.equal(e[title].relation, "your sub-agent");
      assert.ok(e[title].lines.includes(`Final summary: Étape finale : FIN ${label}.`), e[title].lines.join(" | "));
      if (file) assert.ok(e[title].lines.includes(file));
      assert.ok(!e[title].lines.some((l) => l.startsWith("Read files") || l.startsWith("Current step")), "agent terminé : ni lectures ni étape");
    }
    // Dans la conversation enregistrée, les résultats des sous-agents restent sans bulletin.
    assert.ok(!JSON.stringify(readConv(id)).includes("<bulletin>"));
  });

  await step(t, "terminé avant le démarrage : absent ; terminé pendant : présent", async () => {
    await newSession(projet);
    const qd = "ENCHAÎNE ÉCRIS delta.txt ;; FIN delta";
    const dId = await start(qd);
    await finish("Étape finale : FIN delta.");
    const titleD = await titleOf(dId);

    // E démarre après la fin de D, puis attend (PAUSE) ; F démarre et finit pendant ce temps.
    await newSession(projet);
    const qe = "ENCHAÎNE PAUSE 12 echo ;; FIN echo";
    const eId = await start(qe);
    await until(() => stream("echo"), "pause de E commencée");
    const titleE = await titleOf(eId);

    await newSession(projet);
    const qf = "ENCHAÎNE ÉCRIS foxtrot.txt ;; FIN foxtrot";
    const fId = await start(qf);
    await finish("Étape finale : FIN foxtrot.");
    const titleF = await titleOf(fId);
    assert.equal(stream("echo").end, 0, "F a fini pendant la pause de E");

    const rf = leadOf(qf);
    assert.equal(rf.length, 2);
    for (const r of rf) {
      const e = entries(digestOf(r));
      assert.deepEqual(Object.keys(e), [titleE], `F ne voit que E : ${digestOf(r)}`);
      assert.equal(e[titleE].status, "running");
      assert.equal(e[titleE].relation, "another conversation");
    }

    await until(() => leadOf(qe).length === 2, "second tour de E", 30000);
    await saved(eId, (c) => c.messages.at(-1)?.content.includes("Étape finale : FIN echo."), "E terminée");
    const re = leadOf(qe);
    assert.ok(noBulletin(re[0]), `E démarre seule (D a fini avant) : ${digestOf(re[0])}`);
    assert.ok(re[1].at > rf.at(-1).at, "second tour de E après la fin de F (horloge du serveur)");
    const e = entries(digestOf(re[1]));
    assert.deepEqual(Object.keys(e), [titleF], `E voit F, pas D : ${digestOf(re[1])}`);
    assert.ok(!Object.keys(e).includes(titleD));
    assert.equal(e[titleF].status, "finished just now");
    assert.equal(e[titleF].relation, "another conversation");
    assert.ok(e[titleF].lines.includes("Changed files: foxtrot.txt"), e[titleF].lines.join(" | "));
    assert.ok(e[titleF].lines.includes("Final summary: Étape finale : FIN foxtrot."), e[titleF].lines.join(" | "));
  });

  await step(t, "autre dossier de projet : pas de bulletin croisé", async () => {
    // G (dossier principal) tourne ; H (autre dossier) démarre et attend ; I (dossier principal) démarre.
    await newSession(projet);
    const qg = "LENT 25 golf";
    const gId = await start(qg);
    await d.waitText("#messages", "Début de la réponse lente (golf)");
    const titleG = await titleOf(gId);

    await newSession(autre);
    const qh = "ENCHAÎNE PAUSE 10 hotel ;; FIN hotel";
    const hId = await start(qh);
    await until(() => stream("hotel"), "pause de H commencée");
    const titleH = await titleOf(hId);

    await newSession(projet);
    const qi = "Question india";
    await start(qi);
    await finish("pamplemousse");
    const [ri] = leadOf(qi);
    assert.ok(stream("hotel").end === 0 || stream("hotel").end > ri.at, "H tournait pendant la requête de I");
    const e = entries(digestOf(ri));
    assert.deepEqual(Object.keys(e), [titleG], `I voit G, pas H (autre dossier) : ${digestOf(ri)}`);
    assert.ok(!Object.keys(e).includes(titleH));

    // H : jamais de bulletin, bien que G et I travaillent en même temps dans l'autre dossier.
    await until(() => leadOf(qh).length === 2, "second tour de H", 30000);
    const rh = leadOf(qh);
    assert.ok(rh.every(noBulletin), "H ne voit pas les agents de l'autre dossier");
    assert.ok(rh.every((r) => toolNames(r).includes("post_note")), "post_note proposé à H");
    assert.ok(stream("golf").end === 0 || stream("golf").end > rh[1].at, "G tournait pendant le second tour de H");
    assert.ok(leadOf(qg).every(noBulletin), "G a démarré seule");
    await until(() => stream("golf")?.end, "fin de G", 45000);
    await saved(gId, (c) => c.messages.at(-1)?.content.endsWith("golf clémentine."), "G terminée");
  });

  await step(t, "tâches parallèles : bilan enregistré, aucun bilan pour une tâche arrêtée", async () => {
    await newSession(projet);
    const qj = "LENT 35 juliet";
    const id = await start(qj);
    await d.waitText("#messages", "Début de la réponse lente (juliet)");
    const title = await titleOf(id);

    // Brouillon pendant l'exécution : le bouton envoie (au lieu d'arrêter), la question devient une tâche.
    const sendTask = async (q) => {
      await d.type("#input", q);
      await d.waitFor(() => !document.querySelector("#app").classList.contains("is-streaming"), { message: "brouillon : envoi" });
      await d.click("#send-btn");
    };
    const qk = "ENCHAÎNE ÉCRIS tache.txt ;; FIN tâche";
    await sendTask(qk);
    const conv = await saved(id, (c) => c.tasks?.[0]?.status === "done" && c.tasks[0].summary, "bilan de la tâche enregistré");
    assert.equal(conv.tasks.length, 1);
    assert.equal(conv.tasks[0].title, qk);
    assert.equal(conv.tasks[0].summary, "Étape finale : FIN tâche.");
    assert.equal(stream("juliet").end, 0, "le fil principal tourne toujours");

    // La tâche voit le fil principal de sa conversation.
    const rk = leadOf(qk);
    assert.equal(rk.length, 2);
    for (const r of rk) {
      const e = entries(digestOf(r));
      assert.deepEqual(Object.keys(e), [title], digestOf(r));
      assert.equal(e[title].status, "running");
      assert.equal(e[title].relation, "same conversation");
    }

    // Deux autres tâches : M (lente, arrêtée), puis N qui attend et voit M arrêtée, sans bilan.
    const qm = "LENT 30 mike";
    await sendTask(qm);
    await until(() => stream("mike"), "flux de M commencé");
    const qn = "ENCHAÎNE PAUSE 8 november ;; FIN november";
    await sendTask(qn);
    await until(() => stream("november"), "pause de N commencée");
    const m = await d.waitFor(
      (n) => [...document.querySelectorAll(".task-block")].find((b) => b.innerText.includes(n))?.dataset.task,
      { args: [qm], message: "bloc de la tâche M" },
    );
    await d.click(`.task-block[data-task="${m}"] [data-task-stop]`);
    await until(() => stream("mike")?.aborted, "M interrompue côté serveur");
    const stopped = await saved(id, (c) => c.tasks?.find((x) => x.id === m)?.status === "stopped", "M enregistrée « stopped »");
    assert.equal(stopped.tasks.find((x) => x.id === m).summary, undefined, "aucun bilan pour une tâche arrêtée");

    await until(() => leadOf(qn).length === 2, "second tour de N", 30000);
    const rn = leadOf(qn);
    const tm = `${title} › ${qm}`;
    let e = entries(digestOf(rn[0]));
    assert.deepEqual(Object.keys(e).sort(), [title, tm].sort(), `N démarre pendant J et M (la première tâche a fini avant) : ${digestOf(rn[0])}`);
    assert.ok(rn[1].at > stream("mike").end, "second tour de N après l'arrêt de M");
    e = entries(digestOf(rn[1]));
    assert.deepEqual(Object.keys(e).sort(), [title, tm].sort(), digestOf(rn[1]));
    assert.equal(e[tm].status, "stopped just now");
    assert.equal(e[tm].relation, "same conversation");
    assert.ok(!e[tm].lines.some((l) => l.startsWith("Final summary")), `pas de bilan pour M : ${e[tm].lines.join(" | ")}`);
    assert.equal(e[title].status, "running");

    await until(() => stream("juliet")?.end, "fin du fil principal", 45000);
    await idle(d);
    const done = await saved(
      id,
      (c) => c.tasks?.length === 3 && c.tasks.every((x) => x.status !== "running") && c.messages.some((m) => !m.taskId && m.role === "assistant" && m.content.endsWith("juliet clémentine.")),
      "fil principal et tâches terminés",
    );
    // Fil principal (pas une tâche) : aucun bilan ajouté ; bilans des tâches terminées conservés.
    assert.deepEqual(
      done.tasks.map((x) => [x.title, x.status, x.summary]),
      [
        [qk, "done", "Étape finale : FIN tâche."],
        [qm, "stopped", undefined],
        [qn, "done", "Étape finale : FIN november."],
      ],
    );
    assert.ok(!JSON.stringify(done).includes("<bulletin>"));
  });
});
