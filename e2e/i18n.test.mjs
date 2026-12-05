// Interface bilingue : infobulle de consommation (tokens lus en cache), bascule FR ↔ EN en direct
// depuis Réglages → Général (y compris état de la clé, jauge du forfait et panneau Git), et
// captures d'écran des écrans principaux (e2e/artifacts, non suivi).
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { idle, launch, send, setValue, step as stepOf } from "./harness.mjs";

const ARTIFACTS = resolve("e2e/artifacts");

test("interface bilingue", async (t) => {
  const app = await launch(({ root, data }) => {
    const workspace = join(root, "projet");
    mkdirSync(workspace, { recursive: true });
    // Dépôt git avec un fichier non suivi : panneau Git (« Tout indexer », codes d'état).
    execFileSync("git", ["init", "-q"], { cwd: workspace });
    writeFileSync(join(workspace, "notes.txt"), "à indexer\n");
    writeFileSync(join(data, "workspaces.json"), JSON.stringify([workspace]));
  });
  const { d } = app;
  const step = (name, fn) => stepOf(t, d, name, fn);
  const shot = async (name) => {
    mkdirSync(ARTIFACTS, { recursive: true });
    writeFileSync(join(ARTIFACTS, `ui-${name}.png`), await d.screenshot());
  };
  const openSettings = async () => {
    await d.click("#open-settings");
    await d.waitFor(() => document.querySelector("#settings").open, { message: "réglages ouverts" });
    await d.click('.settings-tabs [data-tab="general"]');
  };
  try {
    await step("infobulle de consommation en français", async () => {
      await shot("accueil-fr");
      await send(d, "Bonjour, combien de tokens ?");
      await d.waitText("#messages", "pamplemousse");
      await idle(d);
      await d.waitFor(() => document.querySelector("#usage-info").title.includes("dont 80 lus en cache (tarif réduit)"), { message: "tokens en cache (FR)" });
      await d.waitText("#activity", "Terminé en");
      await shot("chat-fr");
    });

    await step("bascule FR → EN en direct", async () => {
      await d.waitText("#plan-chip", "DIEM du jour");
      await openSettings();
      await shot("reglages-fr");
      await d.waitText("#key-status", "Clé lue depuis la variable d'environnement");
      await setValue(d, "#s-lang", "en");
      await d.waitText("#toast", "Language switched to English.");
      const r = await d.exec(() => ({
        lang: document.documentElement.lang,
        tab: document.querySelector('.settings-tabs [data-tab="general"]').textContent.trim(),
        newChat: document.querySelector("#new-chat-label").textContent,
        usage: document.querySelector("#usage-info").title,
        key: document.querySelector("#key-status").textContent,
        chip: document.querySelector("#plan-chip").textContent,
        chipTitle: document.querySelector("#plan-chip").title,
        activity: document.querySelector("#activity").textContent,
      }));
      // Bilan du dernier tour redessiné dans la nouvelle langue.
      assert.ok(r.activity.includes("Done in") && r.activity.includes("tokens in the conversation"), r.activity);
      assert.equal(r.lang, "en");
      assert.equal(r.tab, "General");
      assert.equal(r.newChat, "New conversation");
      assert.ok(r.usage.includes("including 80 read from cache (reduced rate)"), r.usage);
      // Éléments dynamiques hors du fil : état de la clé, jauge du forfait.
      assert.equal(r.key, "✓ Key read from the VENICE_API_KEY environment variable.");
      assert.ok(r.chip.includes("Daily DIEM") && r.chip.includes("7.5 left"), r.chip);
      assert.ok(r.chipTitle.startsWith("Daily DIEM: "), r.chipTitle);
      await shot("reglages-en");
      await d.click("#settings-save");
      await d.waitFor(() => !document.querySelector("#settings").open, { message: "réglages enregistrés" });
      assert.equal(JSON.parse(readFileSync(join(app.dirs.config, "settings.json"), "utf8")).language, "en", "langue enregistrée");
      await shot("chat-en");
    });

    await step("mode Code en anglais : approbation fetch_url et commande suspecte", async () => {
      await d.click('.mode-tabs [data-mode="code"]');
      await d.waitText(".welcome", "New code session");
      await d.click(".welcome [data-ws]");
      await shot("code-en");
      await send(d, "RÉCUPÈRE https://exemple.invalid/page?x=1");
      await d.waitVisible('.tool.pending [data-approve="deny"]');
      await d.waitText(".tool.pending .tool-approve", "Access this web address?");
      await d.waitText('.tool.pending [data-approve="allow"]', "Allow");
      await shot("approbation-net-en");
      await d.click('.tool.pending [data-approve="deny"]');
      await idle(d);
      await send(d, "SUSPECTE lignes");
      await d.waitVisible('.tool.pending [data-approve="deny"]');
      await d.waitText(".tool.pending .tool-warn", "Warning: this command is long");
      await shot("commande-suspecte-en");
      await d.click('.tool.pending [data-approve="deny"]');
      await idle(d);
      await d.waitFor(() => document.querySelector("#usage-info").title.includes("read from cache"), { message: "tokens en cache (EN)" });
      // Panneau Git en anglais : boutons, codes d'état et infobulles des commandes.
      await d.click("#git-btn");
      await d.waitText("#git-body", "Stage all");
      const git = await d.exec(() => ({
        code: document.querySelector('#git-body .git-file[data-path="notes.txt"] .git-code')?.title,
        fetch: document.querySelector('[data-git-sync="fetch"]').title,
        push: document.querySelector('[data-git-sync="push"]').title,
      }));
      assert.deepEqual(git, { code: "new", fetch: "Fetch remote branches (git fetch --prune)", push: "Send commits to the remote branch (git push)" });
      await shot("git-en");
    });

    await step("bascule EN → FR en direct", async () => {
      await openSettings();
      await setValue(d, "#s-lang", "fr");
      await d.waitText("#toast", "Langue basculée en français.");
      const r = await d.exec(() => ({
        lang: document.documentElement.lang,
        tab: document.querySelector('.settings-tabs [data-tab="general"]').textContent.trim(),
        newChat: document.querySelector("#new-chat-label").textContent,
        usage: document.querySelector("#usage-info").title,
        key: document.querySelector("#key-status").textContent,
        chip: document.querySelector("#plan-chip").textContent,
        stageAll: document.querySelector('#git-body [data-git="stage-all"]')?.textContent,
        code: document.querySelector('#git-body .git-file[data-path="notes.txt"] .git-code')?.title,
        fetch: document.querySelector('[data-git-sync="fetch"]').title,
      }));
      assert.deepEqual([r.lang, r.tab, r.newChat], ["fr", "Général", "Nouvelle session de code"]);
      assert.ok(r.usage.includes("lus en cache"), r.usage);
      assert.equal(r.key, "✓ Clé lue depuis la variable d'environnement VENICE_API_KEY.");
      assert.ok(r.chip.includes("DIEM du jour") && r.chip.includes("7,5 restants"), r.chip);
      assert.deepEqual([r.stageAll, r.code, r.fetch], ["Tout indexer", "nouveau", "Récupérer les branches distantes (git fetch --prune)"]);
      await d.click("#settings-save");
      await d.waitFor(() => !document.querySelector("#settings").open, { message: "réglages enregistrés" });
      await shot("code-fr");
    });
  } finally {
    await app.close();
  }
});
