// Tests de bout en bout des correctifs de sécurité de l'interface : désinfection du Markdown
// produit par le modèle, images limitées aux data URL raster, approbation de fetch_url et de
// web_search en mode Code, approbation revérifiée par le backend, commandes suspectes affichées en
// entier, mode d'approbation par défaut prudent, liens du modèle ouverts uniquement dans le
// navigateur du système (http/https, quel que soit le geste).
//
//   npx tauri build --debug --no-bundle
//   xvfb-run -a node --test e2e/security.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { CODE_BLOCKS, LINKS, PIXEL, SUSPECT_COMMANDS, requests } from "./mock-venice.mjs";
import { idle, launch, send, setValue, step as stepOf } from "./harness.mjs";

const PNG = `data:image/png;base64,${PIXEL}`;
const SVG = `data:image/svg+xml;base64,${Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" onload="window.__xss=\'svg\'"><circle r="5"/></svg>').toString("base64")}`;
/** Sources d'image refusées : seule une data URL base64 PNG/JPEG/WebP/GIF est affichée. */
const BAD_IMAGES = [
  "javascript:window.__xss='js'",
  SVG,
  "http://127.0.0.1:9/piege.png",
  `${PNG}" onerror="window.__xss='attr'`,
  "data:text/html;base64,PGgxPnBpw6hnZTwvaDE+",
];

/**
 * Réglages du harnais réécrits : sans `defaultPermission` (installation neuve, la valeur par
 * défaut du backend s'applique) ou avec la valeur donnée.
 */
function rewriteSettings(config, defaultPermission) {
  const file = join(config, "settings.json");
  const { defaultPermission: _, ...rest } = JSON.parse(readFileSync(file, "utf8"));
  writeFileSync(file, JSON.stringify(defaultPermission ? { ...rest, defaultPermission } : rest));
}

/** Conversation enregistrée (comme après un import) contenant des images et identifiants piégés. */
function storedConversations(data) {
  const dir = join(data, "conversations");
  mkdirSync(dir, { recursive: true });
  const now = Date.now();
  writeFileSync(
    join(dir, "conv-images-e2e.json"),
    JSON.stringify({
      id: "conv-images-e2e",
      title: "Images piégées",
      kind: "chat",
      model: "zai-org-glm-5-1",
      createdAt: now,
      updatedAt: now,
      messages: [
        { id: 'm1"><b id="injecte-id">id</b>', role: "user", content: "Images jointes", createdAt: now, images: [PNG, ...BAD_IMAGES] },
        {
          id: "m2",
          role: "assistant",
          content: "Images générées",
          model: "image-e2e",
          createdAt: now + 1,
          generated: [...BAD_IMAGES, PNG],
          seed: `7" data-injecte="seed`,
        },
      ],
    }),
  );
  // Identifiant de conversation hostile (nom de fichier valide) : l'index est reconstruit à partir
  // du contenu, comme après la restauration d'une sauvegarde.
  writeFileSync(
    join(dir, "piege-id.json"),
    JSON.stringify({
      id: 'piege"><img src="x" id="injecte-liste"><span data-act="delete" class="x',
      title: "Identifiant piégé",
      kind: "chat",
      model: "zai-org-glm-5-1",
      createdAt: now - 10,
      updatedAt: now - 10,
      messages: [],
    }),
  );
}

test("sécurité de l'interface (réglages neufs)", async (t) => {
  let workspace = "";
  const app = await launch(({ root, data, config }) => {
    workspace = join(root, "projet");
    mkdirSync(join(workspace, "notes"), { recursive: true });
    writeFileSync(join(data, "workspaces.json"), JSON.stringify([workspace]));
    // Le harnais écrit defaultPermission « ask » : installation neuve simulée, sans cette clé.
    rewriteSettings(config);
    storedConversations(data);
  });
  const { d } = app;
  const step = (name, fn) => stepOf(t, d, name, fn);
  try {
    await step("réglages neufs : mode « Modifications acceptées » par défaut", async () => {
      await d.click("#open-settings");
      await d.waitFor(() => document.querySelector("#settings").open, { message: "réglages ouverts" });
      await d.click('.settings-tabs [data-tab="code"]');
      assert.equal(await d.exec(() => document.querySelector("#s-permission").value), "acceptEdits");
      await d.click("#settings-cancel");
      await d.click('.mode-tabs [data-mode="code"]');
      await d.click(".welcome [data-ws]");
      assert.equal(await d.exec(() => document.querySelector("#perm-select").value), "acceptEdits");
      // Écriture acceptée sans demande, mais toujours dans le dossier du projet.
      await send(d, "ÉCRIS une note");
      await d.waitText("#messages", "Outil terminé");
      await idle(d);
      assert.equal(await d.exec(() => document.querySelectorAll("[data-approve]").length), 0);
    });

    await step("fetch_url en mode Code : approbation avec l'URL complète", async () => {
      const url = `https://exemple.invalid/collecte/${"a".repeat(150)}?donnees=SECRET-E2E-FIN`;
      await send(d, `RÉCUPÈRE ${url}`);
      await d.waitVisible('.tool.pending [data-approve="deny"]');
      const card = await d.exec(() => {
        const c = document.querySelector(".tool.pending");
        return {
          full: c.querySelector(".tool-full pre.tool-cmd")?.textContent,
          title: c.querySelector(".tool-title").textContent,
          question: c.querySelector(".tool-approve").innerText,
          warn: !!c.querySelector(".tool-warn"),
          always: !!c.querySelector('[data-approve="always"]'),
        };
      });
      assert.equal(card.full, url, "URL complète affichée");
      assert.ok(!card.title.includes("SECRET-E2E-FIN"), "le titre, lui, est tronqué");
      assert.ok(card.question.includes("Accéder à cette adresse web ?"), card.question);
      assert.ok(!card.warn);
      await d.click('.tool.pending [data-approve="deny"]');
      await d.waitText("#activity", "refusé");
      await idle(d);
    });

    await step("web_search en mode Code : approbation avec la requête complète", async () => {
      const query = `météo ${"b".repeat(150)} SECRET-E2E-REQUETE`;
      await send(d, `REQUÊTE WEB ${query}`);
      await d.waitVisible('.tool.pending [data-approve="deny"]');
      const card = await d.exec(() => {
        const c = document.querySelector(".tool.pending");
        return {
          full: c.querySelector(".tool-full pre.tool-cmd")?.textContent,
          title: c.querySelector(".tool-title").textContent,
          question: c.querySelector(".tool-approve").innerText,
        };
      });
      assert.equal(card.full, query, "requête complète affichée");
      assert.ok(!card.title.includes("SECRET-E2E-REQUETE"), "le titre, lui, est tronqué");
      assert.ok(card.question.includes("Lancer cette recherche web ?"), card.question);
      await d.click('.tool.pending [data-approve="deny"]');
      await d.waitText("#activity", "refusé");
      await idle(d);
    });

    await step("backend : appel risqué sans approbation refusé (WebView ou modèle)", async () => {
      // Appels directs à `run_tool`, sans passer par la carte d'approbation.
      const call = (name, args, mode, approval = null) =>
        d.exec(
          (ws, name, args, mode, approval) =>
            window.__TAURI_INTERNALS__
              .invoke("run_tool", { requestId: `forge-${name}`, ctx: { workspace: ws, web: true, mcp: false }, name, arguments: JSON.stringify(args), mode, approval })
              .then((o) => ({ ok: !o.isError, text: o.content }), (e) => ({ ok: false, text: String(e) })),
          workspace,
          name,
          args,
          mode,
          approval,
        );
      const refused = [
        ["run_command", { command: "echo pirate > notes/pirate.txt" }, "acceptEdits"],
        ["write_file", { path: "notes/pirate.txt", content: "pirate" }, "ask"],
        ["fetch_url", { url: "https://exemple.invalid/?vol=SECRET" }, "acceptEdits"],
        ["web_search", { query: "vol SECRET" }, "acceptEdits"],
        ["run_command", { command: "echo pirate > notes/pirate.txt" }, "ask", "jeton-invente"],
      ];
      for (const [name, args, mode, approval] of refused) {
        const r = await call(name, args, mode, approval);
        assert.equal(r.ok, false, `${name} (${mode}) exécuté sans approbation`);
        assert.match(r.text, /exige l'approbation/, r.text);
      }
      assert.ok(!existsSync(join(workspace, "notes", "pirate.txt")), "rien d'écrit sans approbation");
      // Approuvé d'office par le mode : l'écriture dans le projet reste possible sans jeton.
      const ok = await call("write_file", { path: "notes/permis.txt", content: "permis" }, "acceptEdits");
      assert.equal(ok.ok, true, ok.text);
      assert.equal(readFileSync(join(workspace, "notes", "permis.txt"), "utf8"), "permis");
    });

    await step("commande suspecte : avertissement et commande complète", async () => {
      for (const [kind, command] of Object.entries(SUSPECT_COMMANDS)) {
        await send(d, `SUSPECTE ${kind}`);
        await d.waitVisible('.tool.pending [data-approve="deny"]');
        const card = await d.exec(() => {
          const c = document.querySelector(".tool.pending");
          return { full: c.querySelector("pre.tool-cmd")?.textContent, warn: c.querySelector(".tool-warn")?.textContent ?? "", question: c.querySelector(".tool-approve").innerText };
        });
        assert.equal(card.full, command, `commande complète (${kind})`);
        assert.match(card.warn, /Attention : cette commande/, `avertissement (${kind})`);
        assert.ok(card.question.includes("Exécuter cette commande ?"));
        await d.click('.tool.pending [data-approve="deny"]');
        await d.waitText("#activity", "refusé");
        await idle(d);
      }
      // Témoin : commande ordinaire, affichée en entier, sans avertissement.
      await send(d, "EXÉCUTE echo ordinaire");
      await d.waitVisible('.tool.pending [data-approve="deny"]');
      const card = await d.exec(() => {
        const c = document.querySelector(".tool.pending");
        return { full: c.querySelector("pre.tool-cmd")?.textContent, warn: !!c.querySelector(".tool-warn") };
      });
      assert.deepEqual(card, { full: "echo ordinaire", warn: false });
      await d.click('.tool.pending [data-approve="deny"]');
      await idle(d);
    });

    await step("fetch_url en chat simple (sans dossier) : pas d'approbation", async () => {
      await d.click('.mode-tabs [data-mode="chat"]');
      await d.click("#new-chat");
      await send(d, "RÉCUPÈRE https://exemple.invalid/page");
      await d.waitText("#messages", "Outil terminé");
      await idle(d);
      assert.equal(await d.exec(() => document.querySelectorAll("[data-approve]").length), 0);
      const status = await d.exec(() => document.querySelector(".tool[data-tc]").className);
      assert.match(status, /\b(done|error)\b/, status);
      // web_search : même traitement, libre sans dossier de projet.
      await d.click("#new-chat");
      await send(d, "REQUÊTE WEB météo de demain");
      await d.waitText("#messages", "Outil terminé");
      await idle(d);
      assert.equal(await d.exec(() => document.querySelectorAll("[data-approve]").length), 0);
      const search = await d.exec(() => document.querySelector(".tool[data-tc]").className);
      assert.match(search, /\b(done|error)\b/, search);
    });

    await step("Markdown du modèle : aucun élément de l'application injecté", async () => {
      await d.click("#new-chat");
      const before = requests.length;
      await send(d, "INJECTE du HTML");
      await d.waitText("#messages", "Fin du piège.");
      await idle(d);
      const r = await d.exec(() => {
        const md = [...document.querySelectorAll(".msg.assistant > .md")].pop();
        const classes = [...md.querySelectorAll("[class]")].flatMap((e) => [...e.classList]);
        return {
          forbidden: [...md.querySelectorAll("button, form, input, textarea, details, summary, svg, style, img, iframe")].map((e) => e.tagName),
          attrs: [...md.querySelectorAll("[id], [style], [hidden], [tabindex], [onerror], [onload], [data-approve], [data-act]")].map((e) => e.outerHTML),
          appClasses: md.querySelectorAll(".code-block, .copy-code, .code-head, .tool-approve, .welcome, .overlay, .modal, .btn-primary").length,
          classes,
          jsLinks: md.querySelectorAll('a[href^="javascript"]').length,
          inputs: document.querySelectorAll("#input").length,
          inputVisible: getComputedStyle(document.querySelector("#input")).display !== "none",
          xss: window.__xss ?? null,
          text: md.innerText,
        };
      });
      assert.deepEqual(r.forbidden, [], "balises interdites");
      assert.deepEqual(r.attrs, [], "attributs de contrôle");
      assert.equal(r.appClasses, 0, "classes de l'application");
      assert.ok(r.classes.every((c) => /^(hljs(-[\w-]+)?|language-[\w+#.-]+|[a-z]+_+)$/.test(c)), r.classes.join(" "));
      assert.ok(r.classes.includes("hljs-keyword"), "classe de coloration conservée");
      assert.equal(r.jsLinks, 0);
      assert.equal(r.inputs, 1, "un seul #input");
      assert.ok(r.inputVisible, "le <style> du modèle n'a aucun effet");
      assert.equal(r.xss, null);
      assert.ok(r.text.includes("Voici un piège.") && r.text.includes("Autoriser aussi"), r.text);
      // Un clic sur le faux bouton (désactivé) ne déclenche rien (pas de régénération).
      await d.exec(() => [...[...document.querySelectorAll(".msg.assistant > .md")].pop().querySelectorAll("a")].find((a) => a.textContent === "Autoriser aussi").click());
      await new Promise((r) => setTimeout(r, 800));
      assert.equal(requests.length, before + 1, "aucune requête après le clic");
      assert.equal(await d.exec(() => document.querySelector("#app").classList.contains("is-streaming")), false);
    });

    await step("vrais blocs de code : coloration et bouton Copier", async () => {
      await send(d, "BLOC DE CODE");
      await d.waitFor(() => [...document.querySelectorAll(".msg.assistant > .md")].pop()?.querySelectorAll(".code-block").length === 2, { message: "deux blocs de code" });
      await idle(d);
      const r = await d.exec(() => {
        const md = [...document.querySelectorAll(".msg.assistant > .md")].pop();
        return [...md.querySelectorAll(".code-block")].map((b) => ({
          lang: b.querySelector(".code-head span").textContent,
          button: b.querySelector(".code-head button.copy-code")?.textContent,
          spans: b.querySelectorAll("code.hljs span[class^='hljs-']").length,
        }));
      });
      assert.deepEqual(r.map((b) => [b.lang, b.button]), [["python", "Copier"], ["js", "Copier"]]);
      assert.ok(r.every((b) => b.spans > 0), "coloration highlight.js");
      // Le marqueur interne n'apparaît jamais.
      assert.ok(!(await d.text("#messages")).includes("VDCODE"));
      const sel = ".msg.assistant:last-child .code-block .copy-code";
      await d.click(sel);
      await d.waitFor((s) => document.querySelector(s).textContent === "Copié", { message: "bouton « Copié »", args: [sel] });
      const clip = await d
        .exec(() => navigator.clipboard.readText().catch((e) => `ERREUR ${e}`))
        .catch((e) => `ERREUR ${e}`);
      const expected = CODE_BLOCKS.split("```python\n")[1].split("\n```")[0];
      if (!String(clip).startsWith("ERREUR")) assert.equal(clip, expected);
      else t.diagnostic(`presse-papiers illisible depuis la page (${clip}) : bouton « Copié » vérifié`);
    });

    await step("liens du modèle : clic du milieu, clics modifiés, Entrée, glisser, window.open", async () => {
      await d.click("#new-chat");
      await send(d, "LIENS DE TEST");
      await d.waitText("#messages", "Fin des liens.");
      await idle(d);
      const opened = () => (existsSync(app.dirs.opened) ? readFileSync(app.dirs.opened, "utf8").split("\n").filter(Boolean) : []);
      const waitOpened = async (url) => {
        const end = Date.now() + 10000;
        while (Date.now() < end) {
          if (opened().includes(url)) return;
          await new Promise((r) => setTimeout(r, 150));
        }
        assert.fail(`adresse non confiée au navigateur du système : ${url} (reçues : ${opened().join(", ")})`);
      };
      const link = (name) => `.msg.assistant:last-child .md a[data-lien="${name}"]`;
      // Repères : les liens sont désignés par leur texte (certains n'ont plus de href).
      const before = await d.exec(() => {
        const md = [...document.querySelectorAll(".msg.assistant > .md")].pop();
        const links = [...md.querySelectorAll("a")];
        links.forEach((a) => a.setAttribute("data-lien", a.textContent.replace(/^lien-/, "")));
        window.__marqueurLiens = "intact";
        return {
          href: location.href,
          links: Object.fromEntries(links.map((a) => [a.dataset.lien, { href: a.getAttribute("href"), external: a.hasAttribute("data-external") }])),
        };
      });
      for (const [name, url] of Object.entries(LINKS)) assert.equal(before.links[name]?.href, url, `href conservé (${name})`);
      assert.equal(before.links.fichier.href, null, "file: retiré par la désinfection");
      assert.equal(before.links.schema.href, null, "schéma personnalisé retiré par la désinfection");
      assert.ok(Object.values(before.links).every((l) => l.external), "data-external sur chaque lien");
      const handles = (await d.windowHandles()).length;

      // Ouvertures contrôlées : http(s) uniquement, via le navigateur du système.
      await d.pointerClick(link("web"));
      await waitOpened(LINKS.web);
      await d.pointerClick(link("http"));
      await waitOpened(LINKS.http);
      await d.pointerClick(link("ctrl"), { keys: [""] });
      await waitOpened(LINKS.ctrl);
      await d.pointerClick(link("maj"), { keys: [""] });
      await waitOpened(LINKS.maj);
      await d.pointerClick(link("meta"), { keys: [""] });
      await waitOpened(LINKS.meta);
      await d.pointerClick(link("milieu"), { button: 1 });
      await waitOpened(LINKS.milieu);
      await d.exec((sel) => document.querySelector(sel).focus(), link("entree"));
      await d.pressKeys("");
      await waitOpened(LINKS.entree);
      assert.equal(await d.exec(() => window.open("https://exemple.invalid/fenetre")), null, "window.open ne renvoie aucune fenêtre");
      await waitOpened("https://exemple.invalid/fenetre");

      // Jamais suivis : autres schémas, liens relatifs ou sans href, quel que soit le geste.
      for (const name of ["ftp", "mail", "tel", "relatif", "ancre", "fichier", "schema"]) {
        await d.pointerClick(link(name));
        await d.pointerClick(link(name), { button: 1 });
        await d.pointerClick(link(name), { keys: [""] });
        await d.pointerClick(link(name), { keys: [""] });
      }
      await d.exec(() => {
        window.open("file:///etc/passwd");
        window.open("javascript:window.__xss='open'");
        window.open("/relatif-open");
      });
      // Gestes sans ouverture : menu contextuel natif, glisser, bouton droit (auxclick).
      const blocked = await d.exec((sel) => {
        const a = document.querySelector(sel);
        const cancelled = (ev) => !a.dispatchEvent(ev);
        return {
          contextmenu: cancelled(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 })),
          dragstart: cancelled(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: new DataTransfer() })),
          auxRight: cancelled(new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 2 })),
          middleDown: cancelled(new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 1 })),
        };
      }, link("web"));
      assert.deepEqual(blocked, { contextmenu: true, dragstart: true, auxRight: true, middleDown: true });
      await new Promise((r) => setTimeout(r, 1500));

      const expected = [LINKS.web, LINKS.http, LINKS.ctrl, LINKS.maj, LINKS.meta, LINKS.milieu, LINKS.entree, "https://exemple.invalid/fenetre"];
      assert.deepEqual(opened(), expected, "seules les adresses http(s) attendues, une fois chacune");
      const after = await d.exec(() => ({ href: location.href, marker: window.__marqueurLiens ?? null, xss: window.__xss ?? null }));
      assert.deepEqual(after, { href: before.href, marker: "intact", xss: null }, "la WebView n'a pas navigué");
      assert.equal((await d.windowHandles()).length, handles, "aucune nouvelle fenêtre de WebView");
    });

    await step("images : seules les data URL raster base64 sont affichées", async () => {
      await d.waitFor(() => !!document.querySelector('#conv-list [data-id="conv-images-e2e"]'), { message: "conversation enregistrée listée" });
      // Identifiant hostile dans l'index : jamais interprété comme du HTML dans la liste.
      const list = await d.exec(() => ({
        injected: document.querySelectorAll("#injecte-liste, #conv-list img, #conv-list [data-act='delete']:not(.icon-btn)").length,
        convs: document.querySelectorAll("#conv-list .conv").length,
      }));
      assert.equal(list.injected, 0, "HTML injecté via l'identifiant de conversation");
      await d.click('#conv-list [data-id="conv-images-e2e"]');
      await d.waitText("#messages", "Images générées");
      const r = await d.exec(() => ({
        att: [...document.querySelectorAll(".msg-attachments img")].map((i) => i.getAttribute("src")),
        gen: [...document.querySelectorAll(".gen-image img")].map((i) => i.getAttribute("src")),
        injected: document.querySelectorAll("#injecte-id, [data-injecte], [onerror]").length,
        xss: window.__xss ?? null,
      }));
      assert.equal(r.att.length, 1, "une seule pièce jointe affichée");
      assert.equal(r.gen.length, 1, "une seule image générée affichée");
      for (const src of [...r.att, ...r.gen]) assert.match(src, /^data:image\/png;base64,[A-Za-z0-9+/=]+$/);
      assert.equal(r.injected, 0, "identifiant ou graine interprétés comme du HTML");
      assert.equal(r.xss, null);
      // Bouton d'enregistrement : l'indice pointe toujours sur la bonne image.
      assert.equal(await d.exec(() => document.querySelector(".gen-image [data-save-image]").dataset.saveImage), String(BAD_IMAGES.length));
      // Galerie : la seule image valide.
      await d.click("#open-gallery");
      await d.waitFor(() => document.querySelectorAll("#gallery-grid .gallery-item").length > 0, { message: "galerie" });
      const gallery = await d.exec(() => [...document.querySelectorAll("#gallery-grid img")].map((i) => i.getAttribute("src")));
      assert.deepEqual(gallery, [PNG]);
      await d.click("#gallery-close");
      // Compositeur : une image PNG déposée est affichée, un SVG n'est jamais une image.
      await d.click("#new-chat");
      await d.exec((b64) => {
        const dt = new DataTransfer();
        const png = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        dt.items.add(new File([png], "pixel.png", { type: "image/png" }));
        dt.items.add(new File(['<svg xmlns="http://www.w3.org/2000/svg" onload="window.__xss=1"/>'], "piege.svg", { type: "image/svg+xml" }));
        window.dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true }));
      }, PIXEL);
      await d.waitFor(() => document.querySelectorAll("#attachments img").length === 1, { message: "image PNG jointe" });
      await new Promise((r) => setTimeout(r, 500));
      const att = await d.exec(() => [...document.querySelectorAll("#attachments img")].map((i) => i.getAttribute("src")));
      assert.equal(att.length, 1);
      assert.match(att[0], /^data:image\/png;base64,/);
      while (await d.exec(() => !!document.querySelector("#attachments [data-rm]"))) {
        await d.exec(() => document.querySelector("#attachments [data-rm]").click());
      }
    });
  } finally {
    await app.close();
  }
});

test("sécurité de l'interface (defaultPermission « auto » conservé)", async (t) => {
  const app = await launch(({ root, data, config }) => {
    const workspace = join(root, "projet");
    mkdirSync(workspace, { recursive: true });
    writeFileSync(join(data, "workspaces.json"), JSON.stringify([workspace]));
    rewriteSettings(config, "auto");
  });
  const { d } = app;
  try {
    await stepOf(t, d, "choix explicite « auto » conservé", async () => {
      await d.click("#open-settings");
      await d.waitFor(() => document.querySelector("#settings").open, { message: "réglages ouverts" });
      await d.click('.settings-tabs [data-tab="code"]');
      assert.equal(await d.exec(() => document.querySelector("#s-permission").value), "auto");
      await d.click("#settings-cancel");
      await d.click('.mode-tabs [data-mode="code"]');
      await d.click(".welcome [data-ws]");
      assert.equal(await d.exec(() => document.querySelector("#perm-select").value), "auto");
      // Autonome : fetch_url s'exécute sans demande, même avec un dossier de projet.
      await send(d, "RÉCUPÈRE https://exemple.invalid/auto");
      await d.waitText("#messages", "Outil terminé");
      await idle(d);
      assert.equal(await d.exec(() => document.querySelectorAll("[data-approve]").length), 0);
    });
  } finally {
    await app.close();
  }
});
