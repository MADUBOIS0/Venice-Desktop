// Interface bilingue : infobulle de consommation (tokens lus en cache), bascule FR ↔ EN en direct
// depuis Réglages → Général, et captures d'écran des écrans principaux (e2e/artifacts, non suivi).
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { idle, launch, send, setValue, step as stepOf } from "./harness.mjs";

const ARTIFACTS = resolve("e2e/artifacts");

test("interface bilingue", async (t) => {
  const app = await launch(({ root, data }) => {
    const workspace = join(root, "projet");
    mkdirSync(workspace, { recursive: true });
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
      await shot("chat-fr");
    });

    await step("bascule FR → EN en direct", async () => {
      await openSettings();
      await shot("reglages-fr");
      await setValue(d, "#s-lang", "en");
      await d.waitText("#toast", "Language switched to English.");
      const r = await d.exec(() => ({
        lang: document.documentElement.lang,
        tab: document.querySelector('.settings-tabs [data-tab="general"]').textContent.trim(),
        newChat: document.querySelector("#new-chat-label").textContent,
        usage: document.querySelector("#usage-info").title,
      }));
      assert.equal(r.lang, "en");
      assert.equal(r.tab, "General");
      assert.equal(r.newChat, "New conversation");
      assert.ok(r.usage.includes("including 80 read from cache (reduced rate)"), r.usage);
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
      }));
      assert.deepEqual([r.lang, r.tab, r.newChat], ["fr", "Général", "Nouvelle session de code"]);
      assert.ok(r.usage.includes("lus en cache"), r.usage);
      await d.click("#settings-save");
      await d.waitFor(() => !document.querySelector("#settings").open, { message: "réglages enregistrés" });
      await shot("code-fr");
    });
  } finally {
    await app.close();
  }
});
