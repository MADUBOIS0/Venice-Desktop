//! Registre des outils proposés au modèle et exécution des appels.
//! L'interface décide de l'approbation selon le niveau de risque renvoyé ici.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::mcp::McpManager;
use crate::storage::Settings;
use crate::ssh::SshHost;
use crate::target::Target;
use crate::{git, venice, web};

type R<T> = Result<T, String>;

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolContext {
    /// Dossier de projet (mode Code).
    pub workspace: Option<String>,
    #[serde(default)]
    pub web: bool,
    #[serde(default)]
    pub mcp: bool,
    /// Accès système : fichiers hors du dossier de projet autorisés (chemins absolus).
    #[serde(default)]
    pub system: bool,
    /// Projet dont les fichiers de référence sont trop gros pour être joints : outil de recherche.
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Serialize)]
pub struct ToolDef {
    pub definition: Value,
    /// read | write | exec | net | mcp
    /// `net` : requête vers une URL arbitraire choisie par le modèle (fuite de données possible) ;
    /// l'interface demande l'approbation quand la conversation a accès à un dossier de projet.
    pub risk: &'static str,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    /// Diff unifié à afficher dans l'interface (écritures de fichiers).
    pub diff: Option<String>,
}

fn func(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": { "type": "object", "properties": properties, "required": required },
        }
    })
}

/// Recherche intégrée de Venice (`venice_parameters`) : pas d'outil web_search, l'API cherche elle-même.
pub fn native_web_search(settings: &Settings) -> bool {
    settings.web_search_provider == "venice" && venice::is_venice(&settings.base_url)
}

pub fn definitions(ctx: &ToolContext, mcp: &McpManager, shell: &crate::shell::Shell, native_search: bool) -> Vec<ToolDef> {
    let remote = ctx.workspace.as_deref().and_then(crate::target::parse_remote).is_some();
    let (shell_name, shell_hint) = if remote {
        ("bash sur le serveur distant (SSH)".to_string(), "Commands run on the remote server over SSH: use bash/POSIX syntax.")
    } else {
        (shell.name.clone(), crate::shell::guidance(shell))
    };
    let mut out = Vec::new();
    if ctx.web && !native_search {
        out.push(ToolDef {
            risk: "read",
            definition: func(
                "web_search",
                "Recherche sur le web. À utiliser pour toute information récente, factuelle ou que tu ne connais pas avec certitude. Cite ensuite les sources sous forme de liens Markdown.",
                json!({ "query": { "type": "string", "description": "Requête de recherche, concise" } }),
                &["query"],
            ),
        });
    }
    if ctx.web {
        out.push(ToolDef {
            risk: "net",
            definition: func(
                "fetch_url",
                "Télécharge une page web publique et renvoie son texte. Utile pour lire en détail un résultat de recherche ou une URL donnée par l'utilisateur.",
                json!({
                    "url": { "type": "string" },
                    "max_chars": { "type": "integer", "description": "Taille max du texte renvoyé (défaut 20000)" }
                }),
                &["url"],
            ),
        });
    }
    if ctx.workspace.is_some() {
        out.extend([
            ToolDef {
                risk: "read",
                definition: func(
                    "list_files",
                    "Liste les fichiers et dossiers du projet (respecte .gitignore). Les dossiers finissent par /.",
                    json!({
                        "path": { "type": "string", "description": "Dossier relatif à la racine du projet (défaut « . »)" },
                        "depth": { "type": "integer", "description": "Profondeur, de 1 à 6 (défaut 2)" }
                    }),
                    &[],
                ),
            },
            ToolDef {
                risk: "read",
                definition: func(
                    "read_file",
                    "Lit un fichier texte du projet. Le résultat est numéroté (numéro<TAB>contenu) ; les numéros ne font pas partie du fichier.",
                    json!({
                        "path": { "type": "string" },
                        "offset": { "type": "integer", "description": "Première ligne à lire (1 = début)" },
                        "limit": { "type": "integer", "description": "Nombre de lignes (max 2000)" }
                    }),
                    &["path"],
                ),
            },
            ToolDef {
                risk: "read",
                definition: func(
                    "search_files",
                    "Recherche une expression régulière (syntaxe Rust regex) dans les fichiers du projet. Renvoie chemin:ligne: contenu.",
                    json!({
                        "pattern": { "type": "string" },
                        "path": { "type": "string", "description": "Sous-dossier où chercher (défaut « . »)" },
                        "glob": { "type": "string", "description": "Filtre de fichiers, ex. « *.ts » ou « src/**/*.rs »" }
                    }),
                    &["pattern"],
                ),
            },
            ToolDef {
                risk: "write",
                definition: func(
                    "write_file",
                    "Crée ou remplace entièrement un fichier. Pour modifier un fichier existant, préfère edit_file.",
                    json!({ "path": { "type": "string" }, "content": { "type": "string" } }),
                    &["path", "content"],
                ),
            },
            ToolDef {
                risk: "write",
                definition: func(
                    "edit_file",
                    "Remplace un passage exact d'un fichier. old_string doit correspondre exactement (espaces et indentation compris, sans les numéros de ligne) et être unique, sauf si replace_all=true. Lis le fichier avant de le modifier.",
                    json!({
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" },
                        "replace_all": { "type": "boolean" }
                    }),
                    &["path", "old_string", "new_string"],
                ),
            },
            ToolDef {
                risk: "exec",
                definition: func(
                    "run_command",
                    &format!(
                        "Exécute une commande dans la racine du projet (tests, build, git, linters…). Shell : {}. {} Non interactive : stdin est fermé. Sortie limitée à 30 000 caractères.",
                        shell_name,
                        shell_hint
                    ),
                    json!({
                        "command": { "type": "string" },
                        "timeout_seconds": { "type": "integer", "description": "Délai maximal (défaut : réglage de l'application)" }
                    }),
                    &["command"],
                ),
            },
            ToolDef {
                risk: "read",
                definition: func(
                    "git_status",
                    "État git du projet : branche, avance/retard sur la branche distante, fichiers modifiés (format porcelain XY).",
                    json!({}),
                    &[],
                ),
            },
            ToolDef {
                risk: "read",
                definition: func(
                    "git_diff",
                    "Différences git non commitées (ou indexées si staged=true), pour tout le dépôt ou un fichier.",
                    json!({
                        "path": { "type": "string", "description": "Fichier à comparer (défaut : tout le dépôt)" },
                        "staged": { "type": "boolean", "description": "Comparer l'index au lieu de l'arbre de travail" }
                    }),
                    &[],
                ),
            },
            ToolDef {
                risk: "read",
                definition: func(
                    "git_log",
                    "Derniers commits (hash court, sujet, auteur, date).",
                    json!({ "count": { "type": "integer", "description": "Nombre de commits (défaut 15)" } }),
                    &[],
                ),
            },
        ]);
    }
    if ctx.project.is_some() {
        out.push(ToolDef {
            risk: "read",
            definition: func(
                "search_project_files",
                "Recherche des passages dans les fichiers de référence du projet (recherche par mots-clés, locale). Formule des mots-clés précis ; relance avec d'autres termes si le résultat ne suffit pas.",
                json!({ "query": { "type": "string", "description": "Mots-clés ou question" } }),
                &["query"],
            ),
        });
    }
    if ctx.mcp {
        out.extend(mcp.tool_definitions().into_iter().map(|definition| ToolDef { definition, risk: "mcp" }));
    }
    out
}

fn parse_args(arguments: &str) -> R<Map<String, Value>> {
    let v: Value = serde_json::from_str(if arguments.trim().is_empty() { "{}" } else { arguments })
        .map_err(|e| format!("Arguments JSON invalides : {e}"))?;
    match v {
        Value::Object(m) => Ok(m),
        _ => Err("Les arguments doivent être un objet JSON".into()),
    }
}

fn s<'a>(args: &'a Map<String, Value>, key: &str) -> R<&'a str> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("Argument manquant : {key}"))
}

fn opt_s<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn opt_u(args: &Map<String, Value>, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).map(|n| n as usize)
}

fn flag(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).is_some_and(|v| v.as_bool().unwrap_or(v.as_str() == Some("true")))
}

/// Dossier de projet du contexte (local ou SSH), uniquement s'il a été autorisé
/// (boîte de dialogue native ou connexion SSH validée).
fn root(ctx: &ToolContext, approved: &[String], hosts: &[SshHost]) -> R<Target> {
    let ws = ctx.workspace.as_deref().ok_or("Aucun dossier de projet associé à cette conversation")?;
    crate::target::resolve(ws, approved, hosts)
}

/// Outils qui opèrent dans le dossier de projet (mode Code).
const WORKSPACE_TOOLS: [&str; 9] =
    ["list_files", "read_file", "search_files", "write_file", "edit_file", "run_command", "git_status", "git_diff", "git_log"];

/// Le backend n'exécute que les outils réellement activés pour la conversation, même si
/// l'interface (ou un modèle) en appelle un autre.
fn check_enabled(ctx: &ToolContext, name: &str) -> R<()> {
    match name {
        "web_search" | "fetch_url" if !ctx.web => Err(format!("Outil {name} refusé : la recherche web est désactivée pour cette conversation")),
        n if WORKSPACE_TOOLS.contains(&n) && ctx.workspace.is_none() => {
            Err(format!("Outil {n} refusé : aucun dossier de projet n'est associé à cette conversation"))
        }
        "search_project_files" if ctx.project.is_none() => {
            Err("Outil search_project_files refusé : aucun projet volumineux n'est associé à cette conversation".into())
        }
        n if n.starts_with("mcp_") && !ctx.mcp => Err(format!("Outil {n} refusé : les serveurs MCP sont désactivés pour cette conversation")),
        _ => Ok(()),
    }
}

const GIT_WRITE_REFUSED: &str = "Écriture refusée : le dossier .git est protégé";

/// Le chemin traverse-t-il un élément `.git` ? Insensible à la casse, séparateurs `/` et `\`,
/// en ignorant les espaces et points finaux (ignorés par Windows), les flux NTFS
/// (`.git::$INDEX_ALLOCATION`) et le nom court Windows `GIT~1`.
fn has_git_component(path: &str) -> bool {
    path.trim().split(['/', '\\']).any(|c| {
        let c = c.split(':').next().unwrap_or("").trim().trim_end_matches(['.', ' ']);
        c.eq_ignore_ascii_case(".git") || c.eq_ignore_ascii_case("git~1")
    })
}

/// Écritures dans `.git` refusées : `.git/config` (core.fsmonitor, core.hooksPath…) ou
/// `.git/hooks/*` feraient exécuter du code au prochain appel à git, sans approbation « exec ».
/// En local, le chemin réel (liens symboliques résolus) est aussi vérifié.
fn guard_git_write(t: &Target, path: &str) -> R<()> {
    let real = match t {
        Target::Local(root) => crate::workspace::resolve(root, path).ok().map(|resolved| {
            // Seule la partie sous la racine compte : le projet lui-même peut se trouver n'importe où.
            let base = root.canonicalize().unwrap_or_else(|_| root.clone());
            resolved.strip_prefix(&base).unwrap_or(resolved.as_path()).display().to_string()
        }),
        Target::Remote { .. } => None,
    };
    if has_git_component(path) || real.as_deref().is_some_and(has_git_component) {
        return Err(GIT_WRITE_REFUSED.into());
    }
    Ok(())
}

/// Outils dont l'argument `path` désigne un fichier ou un dossier.
const PATH_TOOLS: [&str; 5] = ["list_files", "read_file", "search_files", "write_file", "edit_file"];

/// Cible d'un outil de fichiers : le projet, ou la racine du système si l'accès système est actif
/// et que `path` en sort. Renvoie la cible et le chemin à lui passer.
fn target_for(ctx: &ToolContext, approved: &[String], hosts: &[SshHost], path: &str) -> R<(Target, String)> {
    let t = root(ctx, approved, hosts)?;
    if t.contains(path) {
        return Ok((t, path.to_string()));
    }
    if !ctx.system {
        return Err(format!(
            "Accès refusé : {path} est en dehors du dossier de projet. Pour lire ou modifier des fichiers système, \
             demande à l'utilisateur d'activer « Accès système » (bouton dans la zone de saisie), puis utilise un chemin absolu."
        ));
    }
    let abs = t.absolute(path);
    Ok((t.system_root(&abs), abs))
}

/// Chemin absolu visé par l'appel s'il sort du dossier de projet (accès système), pour l'approbation.
pub fn outside(ctx: &ToolContext, approved: &[String], hosts: &[SshHost], name: &str, arguments: &str) -> R<Option<String>> {
    if !ctx.system || !PATH_TOOLS.contains(&name) {
        return Ok(None);
    }
    let args = parse_args(arguments)?;
    let path = opt_s(&args, "path").unwrap_or(".");
    let t = root(ctx, approved, hosts)?;
    Ok((!t.contains(path)).then(|| t.absolute(path)))
}

/// Diff prévisionnel d'une écriture, pour la demande d'approbation.
pub async fn preview(ctx: &ToolContext, approved: &[String], hosts: &[SshHost], name: &str, arguments: &str) -> R<Option<String>> {
    let args = parse_args(arguments)?;
    match name {
        "write_file" => {
            let (t, path) = target_for(ctx, approved, hosts, s(&args, "path")?)?;
            guard_git_write(&t, &path)?;
            Ok(Some(t.preview_write(&path, s(&args, "content")?).await?))
        }
        "edit_file" => {
            let (t, path) = target_for(ctx, approved, hosts, s(&args, "path")?)?;
            guard_git_write(&t, &path)?;
            Ok(Some(t.preview_edit(&path, s(&args, "old_string")?, s(&args, "new_string")?, flag(&args, "replace_all")).await?))
        }
        _ => Ok(None),
    }
}

pub struct RunEnv<'a> {
    pub app: &'a tauri::AppHandle,
    pub settings: &'a Settings,
    pub api_key: R<String>,
    pub approved: &'a [String],
    pub hosts: &'a [SshHost],
    pub mcp: &'a McpManager,
    pub cancel: Arc<Notify>,
    pub project: Option<crate::storage::Project>,
}

pub async fn run(ctx: &ToolContext, env: RunEnv<'_>, name: &str, arguments: &str) -> ToolOutput {
    match run_inner(ctx, env, name, arguments).await {
        Ok(o) => o,
        Err(e) => ToolOutput { content: format!("Erreur : {e}"), is_error: true, diff: None },
    }
}

async fn run_inner(ctx: &ToolContext, env: RunEnv<'_>, name: &str, arguments: &str) -> R<ToolOutput> {
    check_enabled(ctx, name)?;
    let args = parse_args(arguments)?;
    let text = |content: String| ToolOutput { content, ..Default::default() };
    let target = || root(ctx, env.approved, env.hosts);
    let target_at = |path: &str| target_for(ctx, env.approved, env.hosts, path);
    match name {
        "web_search" => {
            let q = s(&args, "query")?;
            let out = match env.settings.web_search_provider.as_str() {
                "searxng" => web::searxng(&env.settings.searxng_url, q).await?,
                "google" => venice::web_search(&env.settings.base_url, &env.api_key?, "google", q).await?,
                // Brave, sans conservation des requêtes (aussi en repli de la recherche intégrée).
                _ => venice::web_search(&env.settings.base_url, &env.api_key?, "brave", q).await?,
            };
            Ok(text(out))
        }
        "fetch_url" => Ok(text(web::fetch_url(s(&args, "url")?, opt_u(&args, "max_chars").unwrap_or(20_000).clamp(1000, 100_000)).await?)),
        "list_files" => {
            let (t, path) = target_at(opt_s(&args, "path").unwrap_or("."))?;
            Ok(text(t.list_files(&path, opt_u(&args, "depth").unwrap_or(2)).await?))
        }
        "read_file" => {
            let (t, path) = target_at(s(&args, "path")?)?;
            Ok(text(t.read_file(&path, opt_u(&args, "offset"), opt_u(&args, "limit")).await?))
        }
        "search_files" => {
            let (t, path) = target_at(opt_s(&args, "path").unwrap_or("."))?;
            Ok(text(t.search(s(&args, "pattern")?, &path, opt_s(&args, "glob")).await?))
        }
        "write_file" => {
            let (t, path) = target_at(s(&args, "path")?)?;
            guard_git_write(&t, &path)?;
            let (msg, diff) = t.write_file(&path, s(&args, "content")?).await?;
            Ok(ToolOutput { content: msg, is_error: false, diff: Some(diff) })
        }
        "edit_file" => {
            let (t, path) = target_at(s(&args, "path")?)?;
            guard_git_write(&t, &path)?;
            let (msg, diff) = t.edit_file(&path, s(&args, "old_string")?, s(&args, "new_string")?, flag(&args, "replace_all")).await?;
            Ok(ToolOutput { content: msg, is_error: false, diff: Some(diff) })
        }
        "run_command" => {
            let timeout = opt_u(&args, "timeout_seconds").map(|t| t as u64).unwrap_or(env.settings.command_timeout);
            let sh = crate::shell::detect(&env.settings.shell);
            Ok(text(target()?.run_command(&sh, s(&args, "command")?, timeout, env.cancel).await?))
        }
        "search_project_files" => {
            let p = env.project.as_ref().ok_or("Aucun projet associé à cette conversation")?;
            let query = s(&args, "query")?;
            let semantic = match (&env.api_key, crate::semantic::enabled(env.settings)) {
                (Ok(key), true) => crate::semantic::scores(env.app, env.settings, key, p, &crate::knowledge::chunks(p), query).await.ok(),
                _ => None,
            };
            let found = crate::knowledge::search(p, query, crate::knowledge::TOOL_BUDGET, semantic.as_deref());
            Ok(text(if found.is_empty() { "Aucun passage ne correspond ; essaie d'autres mots-clés.".into() } else { found }))
        }
        "git_status" => Ok(text(git::status_text(&git::status(&target()?).await?))),
        "git_diff" => {
            let out = git::diff(&target()?, opt_s(&args, "path"), flag(&args, "staged"), false).await?;
            Ok(text(if out.trim().is_empty() { "Aucune différence.".into() } else { out }))
        }
        "git_log" => {
            let commits = git::log(&target()?, opt_u(&args, "count").unwrap_or(15) as u32).await?;
            Ok(text(if commits.is_empty() {
                "Aucun commit.".into()
            } else {
                commits.iter().map(|c| format!("{} {} ({}, {})", c.hash, c.subject, c.author, c.date)).collect::<Vec<_>>().join("\n")
            }))
        }
        n if n.starts_with("mcp_") => {
            let (content, is_error) = env.mcp.call(n, args).await?;
            Ok(ToolOutput { content, is_error, diff: None })
        }
        other => Err(format!("Outil inconnu : {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("md-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join(".git").join("hooks")).unwrap();
        std::fs::create_dir_all(d.join("src")).unwrap();
        d
    }

    #[test]
    fn git_components_are_detected() {
        for p in [
            ".git",
            ".git/config",
            "./.git/hooks/pre-commit",
            "sub/.git/config",
            ".GIT/config",
            r".Git\hooks\post-checkout",
            "  .git/config  ",
            ".git./config",
            ".git /config",
            ".git::$INDEX_ALLOCATION/config",
            "GIT~1/config",
            "/home/u/repo/.git/config",
            r"C:\repo\.git\config",
        ] {
            assert!(has_git_component(p), "{p} devrait être refusé");
        }
        for p in ["src/main.rs", ".gitignore", ".gitattributes", ".github/workflows/ci.yml", "git/config", "a.git/b", "docs/.gitkeep"] {
            assert!(!has_git_component(p), "{p} devrait être accepté");
        }
    }

    #[test]
    fn writes_into_git_are_refused() {
        let d = tmp();
        let t = Target::Local(d.clone());
        assert_eq!(guard_git_write(&t, ".git/config"), Err(GIT_WRITE_REFUSED.to_string()));
        assert_eq!(guard_git_write(&t, "src/../.git/hooks/pre-commit"), Err(GIT_WRITE_REFUSED.to_string()));
        assert_eq!(guard_git_write(&t, ".GIT/HOOKS/pre-push"), Err(GIT_WRITE_REFUSED.to_string()));
        assert!(guard_git_write(&t, "src/main.rs").is_ok());
        assert!(guard_git_write(&t, ".gitignore").is_ok());
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_into_git_is_refused() {
        let d = tmp();
        std::os::unix::fs::symlink(d.join(".git").join("hooks"), d.join("crochets")).unwrap();
        let t = Target::Local(d.clone());
        assert_eq!(guard_git_write(&t, "crochets/pre-commit"), Err(GIT_WRITE_REFUSED.to_string()));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn disabled_features_are_refused() {
        let names = ["web_search", "fetch_url", "read_file", "write_file", "run_command", "git_log", "mcp_srv_outil", "search_project_files"];
        let off = ToolContext::default();
        for name in names {
            assert!(check_enabled(&off, name).is_err(), "{name} devrait être refusé");
        }
        let on = ToolContext { workspace: Some("/srv/app".into()), web: true, mcp: true, project: Some("p".into()), ..Default::default() };
        for name in names {
            assert!(check_enabled(&on, name).is_ok(), "{name} devrait être accepté");
        }
    }

    /// Variantes supplémentaires de `.git` (Windows : points/espaces finaux, flux NTFS, nom court).
    #[test]
    fn more_git_component_variants() {
        for p in [
            ".git.. ./config",
            ".git. . /hooks/x",
            ".GiT::$DATA",
            ".git:flux",
            ".git::$INDEX_ALLOCATION\\hooks\\pre-commit",
            "git~1/hooks/pre-commit",
            r"GIT~1\config",
            "a/b/../../.git/config",
            "./src/../.git",
            "\t.git/config\n",
            "lib/.git",
        ] {
            assert!(has_git_component(p), "{p:?} devrait être refusé");
        }
        for p in [".gitmodules", ".git-blame-ignore-revs", "git~1x/a", "my.git/x", ".github/x", ".gitlab-ci.yml"] {
            assert!(!has_git_component(p), "{p:?} devrait être accepté");
        }
    }

    /// Liens vers `.git` (dossier, fichier, lien cassé vers un hook à créer) et accès système.
    #[cfg(unix)]
    #[test]
    fn links_into_git_are_refused() {
        use std::os::unix::fs::symlink;
        let d = tmp();
        std::fs::write(d.join(".git").join("config"), "[core]\n").unwrap();
        symlink(d.join(".git"), d.join("depot")).unwrap();
        symlink(d.join(".git").join("config"), d.join("reglages.ini")).unwrap();
        symlink(d.join(".git").join("hooks").join("pre-commit"), d.join("crochet.sh")).unwrap();
        let t = Target::Local(d.clone());
        for p in ["depot/config", "depot/hooks/post-checkout", "reglages.ini", "src/../depot/hooks/x"] {
            assert_eq!(guard_git_write(&t, p), Err(GIT_WRITE_REFUSED.to_string()), "{p}");
        }
        // Lien cassé : le contrôle lexical laisse passer, mais l'écriture refuse le lien.
        assert!(guard_git_write(&t, "crochet.sh").is_ok());
        assert!(crate::workspace::write_file(&d, "crochet.sh", "#!/bin/sh\n").is_err());
        assert!(!d.join(".git").join("hooks").join("pre-commit").exists());
        // Accès système (racine « / ») : le `.git` d'un dépôt quelconque reste protégé.
        let sys = Target::Local(PathBuf::from("/"));
        let abs = d.join(".git").join("config");
        assert_eq!(guard_git_write(&sys, abs.to_str().unwrap()), Err(GIT_WRITE_REFUSED.to_string()));
        assert_eq!(guard_git_write(&sys, d.join("reglages.ini").to_str().unwrap()), Err(GIT_WRITE_REFUSED.to_string()));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn check_enabled_edge_cases() {
        // Dossier de projet seul : pas de web, pas de MCP, pas de recherche de projet.
        let ws = ToolContext { workspace: Some("/srv/app".into()), ..Default::default() };
        for name in WORKSPACE_TOOLS {
            assert!(check_enabled(&ws, name).is_ok(), "{name}");
        }
        for name in ["web_search", "fetch_url", "search_project_files", "mcp_x_y"] {
            assert!(check_enabled(&ws, name).is_err(), "{name}");
        }
        // Projet seul (mode Chat) : aucun outil de fichiers.
        let proj = ToolContext { project: Some("p".into()), ..Default::default() };
        assert!(check_enabled(&proj, "search_project_files").is_ok());
        assert!(check_enabled(&proj, "read_file").is_err());
        // L'accès système n'active rien à lui seul.
        let sys = ToolContext { system: true, ..Default::default() };
        assert!(check_enabled(&sys, "read_file").is_err());
        assert!(check_enabled(&sys, "write_file").is_err());
    }

    /// Le risque deviné par l'interface (`guessRisk`, src/thread.ts) avant le chargement des
    /// définitions doit être celui du registre : un outil de lecture deviné « exec » demanderait
    /// une approbation inutile, un outil d'écriture deviné « read » s'exécuterait sans approbation.
    #[test]
    fn frontend_guess_risk_matches_registry() {
        let src = include_str!("../../src/thread.ts");
        let start = src.find("export function guessRisk").expect("guessRisk introuvable");
        let body = &src[start..start + src[start..].find("\n}").unwrap()];
        let mut guessed = std::collections::HashMap::new();
        for line in body.lines().filter(|l| l.contains("return \"")) {
            let risk = line.rsplit("return \"").next().unwrap().split('"').next().unwrap();
            if line.contains("startsWith(") {
                continue;
            }
            // Noms entre guillemets avant le `return` : `name === "x"` ou liste `[...].includes(name)`.
            let head = line.split(" return ").next().unwrap();
            for name in head.split('"').skip(1).step_by(2) {
                guessed.insert(name.to_string(), risk.to_string());
            }
        }
        let ctx = ToolContext { workspace: Some("/srv/app".into()), web: true, mcp: true, project: Some("p".into()), system: false };
        let defs = definitions(&ctx, &McpManager::default(), &crate::shell::detect("auto"), false);
        let mut seen = Vec::new();
        for d in &defs {
            let name = d.definition["function"]["name"].as_str().unwrap();
            seen.push(name.to_string());
            assert_eq!(guessed.get(name).map(String::as_str), Some(d.risk), "{name} : guessRisk diffère du registre");
        }
        for name in guessed.keys() {
            assert!(seen.contains(name), "guessRisk connaît {name}, absent du registre");
        }
        assert!(body.contains("name.startsWith(\"mcp_\")) return \"mcp\""));
    }
}
