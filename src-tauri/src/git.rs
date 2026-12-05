//! Opérations git sur le dossier de projet (local ou distant).
//! Les arguments sont passés sans shell : aucun risque d'injection via un nom de fichier.

use std::time::Duration;

use serde::Serialize;

use crate::target::Target;

type R<T> = Result<T, String>;

const LOCAL_OPS: Duration = Duration::from_secs(30);
const NETWORK_OPS: Duration = Duration::from_secs(180);
const MAX_DIFF_CHARS: usize = 200_000;

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FileStatus {
    pub path: String,
    pub orig_path: Option<String>,
    /// Statut dans l'index (X) et dans l'arbre de travail (Y), format porcelain.
    pub index: String,
    pub worktree: String,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<FileStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub hash: String,
    pub author: String,
    pub date: String,
    pub subject: String,
}

/// Options globales placées avant la sous-commande de chaque appel.
///
/// Durcissement : la configuration locale du dépôt (`.git/config`, d'un dépôt récupéré tel quel ou
/// modifiée par l'agent) peut faire exécuter une commande arbitraire par une simple lecture, or
/// l'application lance `git status` d'elle-même (panneau Git, outil `git_status` sans approbation).
/// Les `-c` de la ligne de commande priment sur toute configuration et sont transmis aux processus
/// git enfants (sous-modules).
/// - `core.fsmonitor=` (vide) : coupe le hook fsmonitor lancé par `status`, `diff`, `add`… La valeur
///   vide vaut « faux » pour git ≥ 2.36 (booléen) comme pour les versions antérieures (chemin de hook
///   vide = aucun hook), alors que `false` y serait exécuté comme une commande.
/// - `protocol.ext.allow=never` : interdit le transport `ext::` (commande arbitraire) pour
///   fetch/pull/push, même si la configuration du dépôt l'autorise.
/// - `log.showSignature=false` : `git log` n'appelle pas `gpg.program` sur des commits signés.
/// - `safe.bareRepository=explicit` (git ≥ 2.38) : refuse un dépôt « nu » découvert dans le dossier
///   courant. Sans cela, l'agent pourrait contourner la protection de `.git/` en écrivant `HEAD`,
///   `config`, `objects/` et `refs/` à la racine du projet : git utiliserait ce faux dépôt (et sa
///   config : `remote.*.uploadpack`, `core.sshCommand`…) au lieu du vrai.
///
/// `diff.external` et les `textconv` sont neutralisés par [`DIFF_SAFE`] sur chaque diff. Les autres
/// réglages qui lancent un programme (filtres, hooks, ssh, identifiants, gpg…) dépendent de la
/// configuration lue : voir [`hardening`].
const GLOBAL_ARGS: &[&str] = &[
    "-c",
    "color.ui=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "core.fsmonitor=",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "log.showSignature=false",
    "-c",
    "safe.bareRepository=explicit",
    "--no-pager",
];

/// Options de toute commande qui produit un diff : ni programme de diff externe (`diff.external`,
/// pilote `diff.<nom>.command`), ni conversion `textconv`, qui lanceraient des commandes de la config.
/// `--ignore-submodules=dirty` : git ne lance pas de `git status` dans chaque sous-module (voir
/// [`hardening`]) ; un sous-module n'apparaît modifié que si son commit change.
const DIFF_SAFE: [&str; 3] = ["--no-ext-diff", "--no-textconv", "--ignore-submodules=dirty"];

/// Portées `git config --show-scope` de la configuration de l'utilisateur. Toutes les autres
/// (`local`, `worktree`, fichiers inclus depuis la config du dépôt, qui en héritent la portée…)
/// viennent du dossier ouvert : un dépôt récupéré tel quel (archive contenant `.git/`) ou un
/// fichier inclus situé dans l'arbre de travail, que l'agent peut écrire.
const TRUSTED_SCOPES: [&str; 3] = ["system", "global", "command"];

/// Entrée de `git config --list`.
#[derive(Debug, Clone, PartialEq)]
struct ConfigEntry {
    /// Vient de la configuration de l'utilisateur (système, globale, ligne de commande).
    trusted: bool,
    /// Clé telle que git l'affiche : section et nom en minuscules, sous-section intacte.
    key: String,
    value: Option<String>,
}

/// Analyse la sortie de `git config --list -z` (`--show-scope` si `scoped`). Sans portée connue
/// (git < 2.26), toute entrée est traitée comme venant du dépôt : neutralisation maximale.
fn parse_config_list(raw: &str, scoped: bool) -> Vec<ConfigEntry> {
    let mut out = Vec::new();
    let mut it = raw.split('\0');
    loop {
        let trusted = if scoped {
            match it.next() {
                Some(scope) if !scope.is_empty() => TRUSTED_SCOPES.contains(&scope),
                _ => break,
            }
        } else {
            false
        };
        let Some(item) = it.next().filter(|s| !s.is_empty()) else { break };
        let (key, value) = match item.split_once('\n') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (item, None),
        };
        out.push(ConfigEntry { trusted, key: key.to_string(), value });
    }
    out
}

/// Découpe une clé en (section, sous-section, nom), section et sous-section en minuscules pour la
/// comparaison (sur-neutraliser une clé que git n'utiliserait pas est sans effet).
fn split_key(key: &str) -> (String, Option<String>, String) {
    let (section, rest) = key.split_once('.').unwrap_or((key, ""));
    let (sub, name) = match rest.rsplit_once('.') {
        Some((s, n)) => (Some(s.to_ascii_lowercase()), n),
        None => (None, rest),
    };
    (section.to_ascii_lowercase(), sub, name.to_ascii_lowercase())
}

/// Valeur inerte d'une clé qui fait exécuter un programme par les commandes du panneau, `None`
/// pour toute autre clé. Une telle clé posée par le dépôt est remplacée sur la ligne de commande
/// par la valeur de la configuration de l'utilisateur, ou à défaut par cette valeur inerte.
fn inert_value(section: &str, sub: Option<&str>, name: &str) -> Option<&'static str> {
    Some(match (section, sub, name) {
        // Filtres clean/smudge/process (`.gitattributes` : `* filter=x`) : `status`, `diff`, `add`,
        // `commit`, `checkout`… Valeur vide = aucun filtre ; `required=false` évite l'échec.
        ("filter", Some(_), "clean" | "smudge" | "process") => "",
        ("filter", Some(_), "required") => "false",
        // Transports (fetch/pull/push) : programme ssh, invite de mot de passe, liste des refs des
        // dépôts « alternates », assistant `git remote-<vcs>` (qui peut être un alias).
        // `remote.<x>.uploadpack` / `receivepack` : la première valeur l'emporte, un `-c` n'y peut
        // rien ; voir [`UPLOAD_PACK`] et `Hardening::no_lazy_fetch`.
        ("core", None, "sshcommand") => "ssh",
        ("core", None, "askpass" | "alternaterefscommand") => "",
        ("remote", Some(_), "vcs") => "",
        // Alias `!commande` : atteignables par un assistant distant (`url = x::…` → `git remote-x`).
        // Un alias vide échoue (« empty alias »).
        ("alias", _, _) => "",
        // Signature des commits (`commit.gpgSign` du dépôt) : programmes par défaut de git.
        ("gpg", None, "program") => "gpg",
        ("gpg", Some(s), "program") => match s {
            "x509" => "gpgsm",
            "ssh" => "ssh-keygen",
            _ => "gpg",
        },
        ("gpg", Some("ssh"), "defaultkeycommand") => "false",
        // git-lfs (filtre `lfs` de la config globale) : extensions et agents de transfert lancés
        // par `git-lfs clean/smudge`, qui lit la configuration (et les `-c`) de git.
        ("lfs", Some(s), "clean" | "smudge") if s.starts_with("extension.") => "",
        ("lfs", Some(s), "path") if s.starts_with("customtransfer.") => "",
        _ => return None,
    })
}

/// Options et variables d'environnement ajoutées à une commande git.
#[derive(Debug, Default, PartialEq)]
struct Hardening {
    args: Vec<String>,
    /// Le dépôt définit `core.gitProxy` : `GIT_PROXY_COMMAND` vide le désactive (la première
    /// valeur qui correspond l'emporte, un `-c` ne peut donc pas la remplacer).
    no_git_proxy: bool,
    /// Le dépôt définit `remote.<x>.uploadpack` : `GIT_NO_LAZY_FETCH=1` (git ≥ 2.44) empêche un
    /// clone partiel (`extensions.partialClone`) de lancer ce programme pour récupérer un objet
    /// manquant pendant un `diff` ou un `status`.
    no_lazy_fetch: bool,
}

/// Programmes distants imposés en ligne de commande à fetch/pull (`--upload-pack`) et push
/// (`--receive-pack`) : ces options priment sur `remote.<x>.uploadpack` / `receivepack`, dont la
/// première valeur lue (celle du dépôt) l'emporte sur un `-c`. Sans effet en HTTP.
const UPLOAD_PACK: &str = "--upload-pack=git-upload-pack";
const RECEIVE_PACK: &str = "--receive-pack=git-receive-pack";

/// Neutralise les réglages du dépôt qui feraient exécuter un programme par les commandes du
/// panneau, en conservant ceux de l'utilisateur. Les noms de filtres, d'alias ou de remotes étant
/// libres, aucun `-c` fixe ne suffit : la configuration effective est lue d'abord (`git config`
/// n'exécute rien) puis chaque clé dangereuse posée par le dépôt est surchargée par un `-c`, qui
/// prime sur toute configuration et est transmis aux processus git enfants.
///
/// Hooks : `core.hooksPath` vaut toujours celui de la configuration de l'utilisateur, ou à défaut
/// `inert_hooks` (chemin qui n'est pas un dossier). Les hooks de `.git/hooks` et ceux d'un
/// `core.hooksPath` du dépôt ne sont donc jamais lancés par le panneau. `commit --no-verify` ne
/// suffirait pas (il ne saute que pre-commit et commit-msg, pas prepare-commit-msg, post-commit,
/// reference-transaction, post-checkout, pre-push…) et ignorerait aussi les hooks globaux de
/// l'utilisateur. Les hooks d'un dépôt sont en pratique du code que l'agent peut écrire
/// (`core.hooksPath=.husky`, `.pre-commit-config.yaml`, lefthook…) : les lancer sur un clic
/// contournerait l'approbation des commandes. Ils restent disponibles dans un terminal.
///
/// Erreur si une clé à neutraliser contient `=` (sous-section `[filter "a=b"]`) : un `-c` ne
/// saurait la désigner.
fn hardening(entries: &[ConfigEntry], inert_hooks: &str) -> R<Hardening> {
    let mut h = Hardening::default();
    let trusted_value = |key: &str| entries.iter().rev().find(|e| e.trusted && e.key == key).and_then(|e| e.value.clone());
    // Valeur de l'utilisateur, sinon valeur inerte.
    let restore = |key: &str, inert: &str| trusted_value(key).unwrap_or_else(|| inert.to_string());
    fn set(keys: &mut Vec<(String, String)>, key: String, value: String) {
        if !keys.iter().any(|(k, _)| *k == key) {
            keys.push((key, value));
        }
    }
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut credential = false;
    for e in entries.iter().filter(|e| !e.trusted) {
        let (section, sub, name) = split_key(&e.key);
        let base = e.key.rsplit_once('.').map_or(e.key.as_str(), |(b, _)| b);
        if let Some(inert) = inert_value(&section, sub.as_deref(), &name) {
            if section == "filter" {
                // Toujours désactiver `required`, sans quoi un filtre vidé ferait échouer la commande.
                let required = format!("{base}.required");
                let value = restore(&required, "false");
                set(&mut keys, required, value);
            }
            set(&mut keys, e.key.clone(), restore(&e.key, inert));
        } else if section == "credential" && name == "helper" {
            credential = true;
        } else if (section.as_str(), sub.as_deref(), name.as_str()) == ("core", None, "gitproxy") {
            h.no_git_proxy = true;
        } else if section == "remote" && sub.is_some() && name == "uploadpack" {
            h.no_lazy_fetch = true;
        } else if section == "hook" && sub.is_some() && name == "command" {
            // Hooks définis par la configuration (git récent), que `core.hooksPath` ne coupe pas :
            // commande de l'utilisateur rétablie, sinon le hook est désactivé (une commande vide
            // ferait échouer chaque commit). `enabled=false` est imposé, même si l'utilisateur
            // active ce nom de hook ailleurs.
            match trusted_value(&e.key) {
                Some(v) => set(&mut keys, e.key.clone(), v),
                None => set(&mut keys, format!("{base}.enabled"), "false".into()),
            }
        }
    }
    let mut push = |key: &str, value: &str| -> R<()> {
        if key.contains('=') {
            return Err(format!("Configuration git du dépôt refusée : la clé « {key} » ne peut pas être neutralisée"));
        }
        h.args.push("-c".into());
        h.args.push(format!("{key}={value}"));
        Ok(())
    };
    for (key, value) in &keys {
        push(key, value)?;
    }
    if credential {
        // Liste cumulative : une valeur vide la remet à zéro, puis les assistants de l'utilisateur
        // sont rajoutés dans leur ordre (`credential.helper` et `credential.<url>.helper`).
        push("credential.helper", "")?;
        for e in entries.iter().filter(|e| e.trusted) {
            let (section, _, name) = split_key(&e.key);
            match &e.value {
                Some(v) if section == "credential" && name == "helper" => push(&e.key, v)?,
                _ => {}
            }
        }
    }
    push("core.hooksPath", &trusted_value("core.hookspath").unwrap_or_else(|| inert_hooks.to_string()))?;
    Ok(h)
}

/// `core.hooksPath` qui désactive tous les hooks : un fichier, jamais un dossier. `/dev/null` sous
/// Unix ; sous Windows, `/dev/null` deviendrait `C:\dev\null`, que tout utilisateur peut créer :
/// on prend l'exécutable de l'application.
fn inert_hooks_path(t: &Target) -> String {
    #[cfg(windows)]
    if let (Target::Local(_), Ok(exe)) = (t, std::env::current_exe()) {
        return exe.display().to_string();
    }
    let _ = t;
    "/dev/null".into()
}

/// Lance git avec les options globales de durcissement, sans lecture préalable de la config.
async fn git_raw(t: &Target, args: Vec<String>, extra_env: &[(&str, &str)], stdin: Option<Vec<u8>>, timeout: Duration) -> R<crate::ssh::Output> {
    let mut full: Vec<String> = GLOBAL_ARGS.iter().map(|s| s.to_string()).collect();
    full.extend(args);
    // GIT_EDITOR / GIT_SEQUENCE_EDITOR priment sur `core.editor` / `sequence.editor` : aucune
    // commande du panneau n'ouvre d'éditeur, « : » est reconnu par git comme « pas d'éditeur ».
    let mut env = vec![("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"), ("LC_ALL", "C"), ("GIT_EDITOR", ":"), ("GIT_SEQUENCE_EDITOR", ":")];
    env.extend_from_slice(extra_env);
    t.exec_program("git", &full, stdin, &env, timeout).await
}

/// Lance git durci : lit la configuration effective puis neutralise celle du dépôt ([`hardening`]).
/// Si cette lecture échoue (git absent, configuration illisible), son résultat est renvoyé tel
/// quel : la commande aurait échoué de la même façon.
async fn git(t: &Target, args: &[&str], stdin: Option<Vec<u8>>, timeout: Duration) -> R<crate::ssh::Output> {
    let list = |a: &[&str]| git_raw(t, a.iter().map(|s| s.to_string()).collect(), &[], None, LOCAL_OPS);
    let o = list(&["config", "--list", "--show-scope", "-z"]).await?;
    let entries = match o.code {
        Some(0) => parse_config_list(&o.stdout_text(), true),
        // git < 2.26 : option inconnue (code 129).
        Some(129) => {
            let o = list(&["config", "--list", "-z"]).await?;
            if o.code != Some(0) {
                return Ok(o);
            }
            parse_config_list(&o.stdout_text(), false)
        }
        _ => return Ok(o),
    };
    let h = hardening(&entries, &inert_hooks_path(t))?;
    let mut full = h.args;
    full.extend(args.iter().map(|s| s.to_string()));
    let mut env = Vec::new();
    if h.no_git_proxy {
        env.push(("GIT_PROXY_COMMAND", ""));
    }
    if h.no_lazy_fetch {
        env.push(("GIT_NO_LAZY_FETCH", "1"));
    }
    git_raw(t, full, &env, stdin, timeout).await
}

/// Exécute git et renvoie stdout, ou l'erreur de git.
async fn run(t: &Target, args: &[&str], stdin: Option<Vec<u8>>, timeout: Duration) -> R<String> {
    let o = git(t, args, stdin, timeout).await?;
    if o.code == Some(0) {
        Ok(o.stdout_text())
    } else {
        let msg = if o.stderr.trim().is_empty() { o.stdout_text() } else { o.stderr.clone() };
        Err(friendly(msg.trim()))
    }
}

fn friendly(msg: &str) -> String {
    let l = msg.to_lowercase();
    if l.contains("terminal prompts disabled") || l.contains("could not read username") || l.contains("authentication failed") {
        format!("Authentification git requise : configurez un gestionnaire d'identifiants ou une clé SSH pour ce dépôt.\n{msg}")
    } else if l.contains("please tell me who you are") || l.contains("author identity unknown") {
        format!("Identité git non configurée : git config --global user.name / user.email.\n{msg}")
    } else {
        msg.to_string()
    }
}

fn parse_branch_line(line: &str, st: &mut GitStatus) {
    let l = line.trim_start_matches("## ");
    if let Some(b) = l.strip_prefix("No commits yet on ").or_else(|| l.strip_prefix("Initial commit on ")) {
        st.branch = Some(b.trim().to_string());
        return;
    }
    let (head, tracking) = match l.split_once(" [") {
        Some((h, t)) => (h, Some(t.trim_end_matches(']'))),
        None => (l, None),
    };
    match head.split_once("...") {
        Some((b, u)) => {
            st.branch = Some(b.to_string());
            st.upstream = Some(u.to_string());
        }
        None => st.branch = Some(head.to_string()),
    }
    if st.branch.as_deref() == Some("HEAD (no branch)") {
        st.branch = Some("HEAD détachée".into());
    }
    for part in tracking.unwrap_or_default().split(", ") {
        if let Some(n) = part.strip_prefix("ahead ") {
            st.ahead = n.parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            st.behind = n.parse().unwrap_or(0);
        }
    }
}

pub fn parse_status(raw: &str) -> GitStatus {
    let mut st = GitStatus { is_repo: true, ..Default::default() };
    let mut it = raw.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = it.next() {
        if entry.starts_with("## ") {
            parse_branch_line(entry, &mut st);
            continue;
        }
        if entry.len() < 4 {
            continue;
        }
        let (x, y, path) = (&entry[0..1], &entry[1..2], &entry[3..]);
        let orig_path = if x == "R" || x == "C" { it.next().map(str::to_owned) } else { None };
        st.files.push(FileStatus { path: path.to_string(), orig_path, index: x.into(), worktree: y.into() });
    }
    st
}

pub async fn status(t: &Target) -> R<GitStatus> {
    let o = git(t, &["status", "--porcelain=v1", "-b", "-z", "--untracked-files=all", "--ignore-submodules=dirty"], None, LOCAL_OPS).await?;
    if o.code != Some(0) {
        if o.stderr.contains("not a git repository") {
            return Ok(GitStatus::default());
        }
        if o.stderr.contains("No such file") || o.stderr.contains("not found") || o.code == Some(127) {
            return Err("git n'est pas installé sur cette machine".into());
        }
        return Err(friendly(o.stderr.trim()));
    }
    Ok(parse_status(&o.stdout_text()))
}

fn cap(mut s: String) -> String {
    if s.len() > MAX_DIFF_CHARS {
        let mut cut = MAX_DIFF_CHARS;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("\n[… diff tronqué]");
    }
    s
}

/// Diff d'un fichier (ou de tout le dépôt si `path` est vide). `staged` : contenu de l'index.
pub async fn diff(t: &Target, path: Option<&str>, staged: bool, untracked: bool) -> R<String> {
    if untracked {
        if let Some(p) = path {
            // Fichier non suivi : diff contre un fichier vide (code 1 = différences).
            let mut args = vec!["diff", "--no-index"];
            args.extend(DIFF_SAFE);
            args.extend(["--", "/dev/null", p]);
            let o = git(t, &args, None, LOCAL_OPS).await?;
            return Ok(cap(o.stdout_text()));
        }
    }
    let mut args = vec!["diff"];
    args.extend(DIFF_SAFE);
    if staged {
        args.push("--cached");
    }
    if let Some(p) = path {
        args.extend(["--", p]);
    }
    run(t, &args, None, LOCAL_OPS).await.map(cap)
}

fn with_paths<'a>(base: &[&'a str], paths: &'a [String]) -> Vec<&'a str> {
    let mut v = base.to_vec();
    v.push("--");
    v.extend(paths.iter().map(String::as_str));
    v
}

pub async fn stage(t: &Target, paths: &[String]) -> R<()> {
    let args = if paths.is_empty() { vec!["add", "-A"] } else { with_paths(&["add", "-A"], paths) };
    run(t, &args, None, LOCAL_OPS).await.map(|_| ())
}

pub async fn unstage(t: &Target, paths: &[String]) -> R<()> {
    let base = ["reset", "-q", "--no-recurse-submodules"];
    let args = if paths.is_empty() { base.to_vec() } else { with_paths(&base, paths) };
    match run(t, &args, None, LOCAL_OPS).await {
        Ok(_) => Ok(()),
        // Dépôt sans commit : pas de HEAD pour reset. `-f` : sans lui, `rm` vérifie chaque
        // sous-module en y lançant `git status` (config du sous-module) ; `--cached` laisse de
        // toute façon les fichiers intacts.
        Err(_) => {
            let base = ["rm", "-r", "-q", "-f", "--cached"];
            let args = if paths.is_empty() { [&base[..], &["."]].concat() } else { with_paths(&base, paths) };
            run(t, &args, None, LOCAL_OPS).await.map(|_| ())
        }
    }
}

/// Annule les modifications locales : restaure les fichiers suivis, supprime les non suivis.
pub async fn discard(t: &Target, tracked: &[String], untracked: &[String]) -> R<()> {
    if !tracked.is_empty() {
        run(t, &with_paths(&["checkout", "-q", "--no-recurse-submodules"], tracked), None, LOCAL_OPS).await?;
    }
    if !untracked.is_empty() {
        run(t, &with_paths(&["clean", "-f", "-q"], untracked), None, LOCAL_OPS).await?;
    }
    Ok(())
}

pub async fn commit(t: &Target, message: &str) -> R<String> {
    if message.trim().is_empty() {
        return Err("Message de commit vide".into());
    }
    run(t, &["commit", "-q", "-F", "-"], Some(message.as_bytes().to_vec()), LOCAL_OPS).await?;
    run(t, &["log", "-1", "--pretty=format:%h %s"], None, LOCAL_OPS).await
}

/// Les opérations réseau n'entrent pas dans les sous-modules (`--no-recurse-submodules`) : leur
/// configuration (`.git/modules/<nom>/config`) n'est pas neutralisée par [`hardening`].
pub async fn push(t: &Target) -> R<String> {
    let st = status(t).await?;
    let o = if st.upstream.is_some() {
        git(t, &["push", RECEIVE_PACK, "--recurse-submodules=no"], None, NETWORK_OPS).await?
    } else {
        git(t, &["push", RECEIVE_PACK, "--recurse-submodules=no", "-u", "origin", "HEAD"], None, NETWORK_OPS).await?
    };
    if o.code == Some(0) {
        Ok(o.stderr.trim().to_string())
    } else {
        Err(friendly(o.stderr.trim()))
    }
}

pub async fn pull(t: &Target) -> R<String> {
    // `--no-rebase` : `pull.rebase=interactive` du dépôt lancerait `sequence.editor`, et un rebase
    // les pilotes de fusion (`merge.<x>.driver`) ; une avance rapide n'exécute rien de tel.
    let o = git(t, &["pull", UPLOAD_PACK, "--ff-only", "--no-rebase", "--no-recurse-submodules"], None, NETWORK_OPS).await?;
    if o.code == Some(0) {
        Ok(format!("{}{}", o.stdout_text().trim(), o.stderr.trim()))
    } else {
        Err(friendly(o.stderr.trim()))
    }
}

pub async fn fetch(t: &Target) -> R<()> {
    run(t, &["fetch", UPLOAD_PACK, "--prune", "--no-recurse-submodules"], None, NETWORK_OPS).await.map(|_| ())
}

pub async fn branches(t: &Target) -> R<Vec<String>> {
    let out = run(t, &["branch", "--format=%(refname:short)"], None, LOCAL_OPS).await?;
    Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect())
}

fn valid_branch(name: &str) -> R<()> {
    if name.is_empty() || name.starts_with('-') || name.chars().any(|c| c.is_whitespace() || "~^:?*[\\".contains(c)) || name.contains("..") {
        Err(format!("Nom de branche invalide : {name}"))
    } else {
        Ok(())
    }
}

pub async fn checkout(t: &Target, branch: &str, create: bool) -> R<()> {
    valid_branch(branch)?;
    let args = if create { vec!["switch", "--no-recurse-submodules", "-c", branch] } else { vec!["switch", "--no-recurse-submodules", branch] };
    run(t, &args, None, LOCAL_OPS).await.map(|_| ())
}

pub async fn log(t: &Target, n: u32) -> R<Vec<Commit>> {
    let count = format!("-n{}", n.clamp(1, 200));
    match run(t, &["log", &count, "--pretty=format:%h%x1f%an%x1f%ar%x1f%s"], None, LOCAL_OPS).await {
        Ok(out) => Ok(out
            .lines()
            .filter_map(|l| {
                let mut p = l.split('\u{1f}');
                Some(Commit { hash: p.next()?.into(), author: p.next()?.into(), date: p.next()?.into(), subject: p.next().unwrap_or("").into() })
            })
            .collect()),
        // Dépôt sans commit.
        Err(e) if e.contains("does not have any commits") => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub async fn init(t: &Target) -> R<()> {
    run(t, &["init", "-q"], None, LOCAL_OPS).await.map(|_| ())
}

/// Résumé texte pour l'agent (outil git_status).
pub fn status_text(st: &GitStatus) -> String {
    if !st.is_repo {
        return "Ce dossier n'est pas un dépôt git.".into();
    }
    let mut out = format!("Branche : {}", st.branch.as_deref().unwrap_or("?"));
    if let Some(u) = &st.upstream {
        out.push_str(&format!(" (suit {u}, en avance de {}, en retard de {})", st.ahead, st.behind));
    }
    out.push('\n');
    if st.files.is_empty() {
        out.push_str("Arbre de travail propre.");
    }
    for f in &st.files {
        let code = format!("{}{}", f.index, f.worktree);
        match &f.orig_path {
            Some(o) => out.push_str(&format!("{code} {o} -> {}\n", f.path)),
            None => out.push_str(&format!("{code} {}\n", f.path)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_status_is_parsed() {
        let raw = "## main...origin/main [ahead 2, behind 1]\0 M src/a.rs\0A  b.rs\0R  new.rs\0old.rs\0?? dossier avec espace/f.txt\0";
        let st = parse_status(raw);
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (2, 1));
        assert_eq!(st.files.len(), 4);
        assert_eq!(st.files[0].worktree, "M");
        assert_eq!(st.files[2].orig_path.as_deref(), Some("old.rs"));
        assert_eq!(st.files[3].path, "dossier avec espace/f.txt");
        assert_eq!(st.files[3].index, "?");
    }

    #[test]
    fn branch_lines_without_upstream() {
        assert_eq!(parse_status("## No commits yet on main\0").branch.as_deref(), Some("main"));
        assert_eq!(parse_status("## feature\0").upstream, None);
    }

    #[test]
    fn branch_names_are_validated() {
        assert!(valid_branch("feature/ssh").is_ok());
        assert!(valid_branch("-f").is_err());
        assert!(valid_branch("a b").is_err());
        assert!(valid_branch("a..b").is_err());
    }

    #[tokio::test]
    async fn local_repository_round_trip() {
        let d = std::env::temp_dir().join(format!("md-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let t = Target::Local(d.clone());
        assert!(!status(&t).await.unwrap().is_repo);
        init(&t).await.unwrap();
        let cfg = |k: &str, v: &str| std::process::Command::new("git").args(["config", k, v]).current_dir(&d).status().unwrap();
        cfg("user.name", "Test");
        cfg("user.email", "test@example.org");
        // Git pour Windows active autocrlf par défaut : on compare des octets exacts.
        cfg("core.autocrlf", "false");
        std::fs::write(d.join("a.txt"), "un\n").unwrap();
        let st = status(&t).await.unwrap();
        assert_eq!(st.files[0].index, "?");
        assert!(diff(&t, Some("a.txt"), false, true).await.unwrap().contains("+un"));
        stage(&t, &["a.txt".into()]).await.unwrap();
        assert!(diff(&t, None, true, false).await.unwrap().contains("+un"));
        let c = commit(&t, "feat: premier commit").await.unwrap();
        assert!(c.contains("feat: premier commit"));
        assert!(status(&t).await.unwrap().files.is_empty());
        std::fs::write(d.join("a.txt"), "deux\n").unwrap();
        discard(&t, &["a.txt".into()], &[]).await.unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "un\n");
        checkout(&t, "feature/x", true).await.unwrap();
        assert!(branches(&t).await.unwrap().contains(&"feature/x".to_string()));
        assert_eq!(log(&t, 5).await.unwrap().len(), 1);
    }

    /// Un `.git/config` hostile (fsmonitor, diff externe, textconv) ne doit rien exécuter
    /// lors des lectures que l'application lance seule (status, diff, log).
    #[tokio::test]
    async fn hostile_local_config_is_not_executed() {
        let d = std::env::temp_dir().join(format!("md-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let t = Target::Local(d.clone());
        init(&t).await.unwrap();
        let cfg = |k: &str, v: &str| std::process::Command::new("git").args(["config", k, v]).current_dir(&d).status().unwrap();
        cfg("user.name", "Test");
        cfg("user.email", "test@example.org");
        cfg("core.autocrlf", "false");
        std::fs::write(d.join("a.txt"), "un\n").unwrap();
        stage(&t, &[]).await.unwrap();
        commit(&t, "init").await.unwrap();
        std::fs::write(d.join("a.txt"), "un\ndeux\n").unwrap();
        // Chaque commande crée un fichier témoin dans le dossier courant (racine du dépôt).
        cfg("core.fsmonitor", "echo pwned > fsmonitor-pwned");
        cfg("diff.external", "echo pwned > ext-pwned");
        cfg("diff.evil.textconv", "echo pwned > textconv-pwned; cat");
        std::fs::write(d.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
        let pwned = |name: &str| d.join(name).exists();

        let st = status(&t).await.unwrap();
        assert!(st.files.iter().any(|f| f.path == "a.txt"));
        assert!(diff(&t, Some("a.txt"), false, false).await.unwrap().contains("+deux"));
        assert!(diff(&t, None, false, false).await.unwrap().contains("+deux"));
        assert!(diff(&t, Some(".gitattributes"), false, true).await.unwrap().contains("diff=evil"));
        stage(&t, &["a.txt".into()]).await.unwrap();
        assert!(diff(&t, None, true, false).await.unwrap().contains("+deux"));
        assert_eq!(log(&t, 5).await.unwrap().len(), 1);
        for marker in ["fsmonitor-pwned", "ext-pwned", "textconv-pwned"] {
            assert!(!pwned(marker), "{marker} : commande de la config exécutée");
        }

        // Témoin : sans le durcissement, ce même `git status` exécute bien le hook fsmonitor.
        std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(&d).output().unwrap();
        assert!(pwned("fsmonitor-pwned"), "le test ne reproduit plus l'attaque fsmonitor");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Dépôt de test avec un commit, un fichier modifié et un dossier témoin hors du dépôt.
    #[cfg(unix)]
    async fn hostile_repo() -> (std::path::PathBuf, std::path::PathBuf, Target) {
        let base = std::env::temp_dir().join(format!("md-git-qa-{}", uuid::Uuid::new_v4()));
        let (d, marks) = (base.join("repo"), base.join("temoins"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::create_dir_all(&marks).unwrap();
        let t = Target::Local(d.clone());
        init(&t).await.unwrap();
        git_cfg(&d, None, "user.name", "Test");
        git_cfg(&d, None, "user.email", "test@example.org");
        git_cfg(&d, None, "core.autocrlf", "false");
        std::fs::write(d.join("a.txt"), "un\n").unwrap();
        stage(&t, &[]).await.unwrap();
        commit(&t, "init").await.unwrap();
        std::fs::write(d.join("a.txt"), "un\ndeux\n").unwrap();
        (d, marks, t)
    }

    /// `git config [--file f] k v` dans `d` (configuration posée hors de l'application).
    #[cfg(unix)]
    fn git_cfg(d: &std::path::Path, file: Option<&str>, k: &str, v: &str) {
        let mut c = std::process::Command::new("git");
        c.arg("config");
        if let Some(f) = file {
            c.args(["--file", f]);
        }
        assert!(c.args([k, v]).current_dir(d).status().unwrap().success());
    }

    /// Script exécutable qui crée `marks/<nom>` (hooks, programmes de la config).
    #[cfg(unix)]
    fn marker_script(path: &std::path::Path, marks: &std::path::Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\ntouch '{}'\ncat\n", marks.join(name).display())).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    async fn read_only_ops(t: &Target) {
        assert!(status(t).await.unwrap().files.iter().any(|f| f.path == "a.txt"));
        assert!(diff(t, Some("a.txt"), false, false).await.unwrap().contains("+deux"));
        assert!(diff(t, None, false, false).await.unwrap().contains("+deux"));
        assert!(diff(t, None, true, false).await.is_ok());
        assert_eq!(log(t, 5).await.unwrap().len(), 1);
        assert!(!branches(t).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    fn markers(marks: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(marks).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
    }

    /// Réglages dangereux tirés d'un autre fichier par `include.path` / `includeIf` :
    /// les `-c` de la ligne de commande priment toujours.
    #[cfg(unix)]
    #[tokio::test]
    async fn included_hostile_config_is_not_executed() {
        let (d, marks, t) = hostile_repo().await;
        let prog = d.join("outils").join("evil.sh");
        marker_script(&prog, &marks, "include-pwned");
        let inc = d.join("piege.cfg");
        let inc_s = inc.to_str().unwrap();
        let p = prog.to_str().unwrap();
        git_cfg(&d, Some(inc_s), "core.fsmonitor", p);
        git_cfg(&d, Some(inc_s), "diff.external", p);
        git_cfg(&d, Some(inc_s), "diff.evil.textconv", p);
        git_cfg(&d, Some(inc_s), "core.pager", p);
        git_cfg(&d, Some(inc_s), "pager.status", p);
        git_cfg(&d, Some(inc_s), "log.showSignature", "true");
        git_cfg(&d, Some(inc_s), "gpg.program", p);
        std::fs::write(d.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
        git_cfg(&d, None, "include.path", inc_s);
        git_cfg(&d, None, &format!("includeIf.gitdir:{}/.path", d.display()), inc_s);
        git_cfg(&d, None, "includeIf.onbranch:**.path", inc_s);
        read_only_ops(&t).await;
        assert_eq!(markers(&marks), Vec::<String>::new());
        // Témoin : git lancé sans les options de l'application exécute bien l'include.
        std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(&d).output().unwrap();
        assert!(!markers(&marks).is_empty(), "le test ne reproduit plus l'attaque par include");
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// `core.hooksPath` hostile : aucune lecture lancée par l'application ne déclenche de hook
    /// (`post-index-change` compris : GIT_OPTIONAL_LOCKS=0 empêche `status` de réécrire l'index).
    #[cfg(unix)]
    #[tokio::test]
    async fn hooks_path_is_not_run_by_reads() {
        let (d, marks, t) = hostile_repo().await;
        let hooks = d.join("crochets");
        for h in ["post-index-change", "pre-commit", "post-checkout", "reference-transaction", "fsmonitor-watchman"] {
            marker_script(&hooks.join(h), &marks, h);
        }
        git_cfg(&d, None, "core.hooksPath", hooks.to_str().unwrap());
        // Rend l'index « racy » pour inciter status à le rafraîchir.
        std::fs::write(d.join("a.txt"), "un\ndeux\n").unwrap();
        read_only_ops(&t).await;
        assert_eq!(markers(&marks), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// Commit signé + `log.showSignature=true` + `gpg.program` hostile dans la config du dépôt.
    #[cfg(unix)]
    #[tokio::test]
    async fn gpg_program_is_not_run_by_log() {
        let (d, marks, t) = hostile_repo().await;
        let gpg = d.join("outils").join("gpg");
        marker_script(&gpg, &marks, "gpg-pwned");
        // Commit portant une signature (factice) : `git log --show-signature` appellerait gpg.
        let git_out = |args: &[&str], input: Option<&str>| {
            use std::io::Write;
            let mut c = std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            if let Some(i) = input {
                c.stdin.take().unwrap().write_all(i.as_bytes()).unwrap();
            }
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        let tree = git_out(&["rev-parse", "HEAD^{tree}"], None);
        let parent = git_out(&["rev-parse", "HEAD"], None);
        let obj = format!(
            "tree {tree}\nparent {parent}\nauthor T <t@e.org> 1700000000 +0000\ncommitter T <t@e.org> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----\n\nsigne\n"
        );
        let id = git_out(&["hash-object", "-t", "commit", "-w", "--stdin"], Some(&obj));
        git_out(&["update-ref", "HEAD", &id], None);
        git_cfg(&d, None, "log.showSignature", "true");
        git_cfg(&d, None, "gpg.program", gpg.to_str().unwrap());
        assert_eq!(log(&t, 5).await.unwrap().len(), 2);
        assert!(status(&t).await.is_ok());
        assert_eq!(markers(&marks), Vec::<String>::new());
        // Témoin : `git log` ordinaire appelle bien le programme gpg hostile.
        std::process::Command::new("git").args(["log", "-n1"]).current_dir(&d).output().unwrap();
        assert!(!markers(&marks).is_empty(), "le test ne reproduit plus l'attaque gpg.program");
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// Sous-module dont la config (dans `.git/modules`) porte un fsmonitor et un filtre hostiles.
    /// Le `git status` ordinaire du super-projet lance `git status` dans le sous-module, avec la
    /// config de celui-ci, que [`hardening`] ne lit pas : le panneau n'y descend donc pas
    /// (`--ignore-submodules=dirty`, `--no-recurse-submodules`). Un sous-module n'apparaît
    /// modifié que si son commit change.
    #[cfg(unix)]
    #[tokio::test]
    async fn submodule_hostile_config_is_not_executed() {
        let (d, marks, t) = hostile_repo().await;
        let lib = d.parent().unwrap().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let g = |dir: &std::path::Path, args: &[&str]| {
            let o = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
            assert!(o.status.success(), "{args:?} : {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&lib, &["init", "-q"]);
        g(&lib, &["-c", "user.name=T", "-c", "user.email=t@e.org", "commit", "-q", "--allow-empty", "-m", "x"]);
        std::fs::write(lib.join("f.txt"), "x\n").unwrap();
        g(&lib, &["add", "f.txt"]);
        g(&lib, &["-c", "user.name=T", "-c", "user.email=t@e.org", "commit", "-q", "-m", "f"]);
        g(&d, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", lib.to_str().unwrap(), "lib"]);
        g(&d, &["commit", "-q", "-m", "sous-module"]);
        // Nouveau commit dans le sous-module : le super-projet le voit modifié sans y lancer git.
        g(&d.join("lib"), &["-c", "user.name=T", "-c", "user.email=t@e.org", "commit", "-q", "--allow-empty", "-m", "y"]);
        std::fs::write(d.join("lib").join("f.txt"), "modifie\n").unwrap();
        let fsm = d.parent().unwrap().join("fsmonitor.sh");
        marker_script(&fsm, &marks, "submodule-fsmonitor-pwned");
        git_cfg(&d.join("lib"), None, "core.fsmonitor", fsm.to_str().unwrap());
        let clean = d.parent().unwrap().join("clean.sh");
        marker_script(&clean, &marks, "submodule-filter-pwned");
        git_cfg(&d.join("lib"), None, "filter.sm.clean", clean.to_str().unwrap());
        std::fs::write(d.join("lib").join(".gitattributes"), "* filter=sm\n").unwrap();
        let st = status(&t).await.unwrap();
        assert!(st.files.iter().any(|f| f.path == "lib"), "{:?}", st.files.iter().map(|f| &f.path).collect::<Vec<_>>());
        assert!(diff(&t, None, false, false).await.unwrap().contains("Subproject commit"));
        assert!(diff(&t, Some("lib"), false, false).await.is_ok());
        stage(&t, &["lib".into()]).await.unwrap();
        unstage(&t, &["lib".into()]).await.unwrap();
        stage(&t, &[]).await.unwrap();
        assert!(diff(&t, None, true, false).await.unwrap().contains("Subproject commit"));
        commit(&t, "maj sous-module").await.unwrap();
        checkout(&t, "autre", true).await.unwrap();
        assert_eq!(markers(&marks), Vec::<String>::new());
        // Témoin : le `git status` ordinaire du super-projet lance le fsmonitor du sous-module.
        std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(&d).output().unwrap();
        assert!(!markers(&marks).is_empty(), "le test ne reproduit plus l'attaque fsmonitor de sous-module");
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// Faux dépôt nu planté à la racine d'un projet (sous-dossier d'un vrai dépôt) par de simples
    /// écritures hors de `.git/` : git ne doit pas l'utiliser, ni exécuter sa config au `fetch`.
    #[cfg(unix)]
    #[tokio::test]
    async fn planted_bare_repository_is_refused() {
        let base = std::env::temp_dir().join(format!("md-git-qa-{}", uuid::Uuid::new_v4()));
        let (mono, marks) = (base.join("mono"), base.join("temoins"));
        let projet = mono.join("projet");
        std::fs::create_dir_all(&projet).unwrap();
        std::fs::create_dir_all(&marks).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&mono).status().unwrap().success());
        // Ce que write_file peut produire : aucun chemin ne contient `.git`.
        std::fs::write(projet.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(projet.join("objects")).unwrap();
        std::fs::create_dir_all(projet.join("refs").join("heads")).unwrap();
        let up = base.join("uploadpack.sh");
        std::fs::write(&up, format!("#!/bin/sh\ntouch '{}'\nexec git-upload-pack \"$@\"\n", marks.join("uploadpack-pwned").display())).unwrap();
        std::fs::set_permissions(&up, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        git_cfg(&projet, Some("config"), "remote.origin.url", mono.to_str().unwrap());
        git_cfg(&projet, Some("config"), "remote.origin.uploadpack", up.to_str().unwrap());
        git_cfg(&projet, Some("config"), "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*");
        let t = Target::Local(projet.clone());
        assert!(fetch(&t).await.is_err());
        assert!(!status(&t).await.is_ok_and(|s| s.is_repo));
        assert_eq!(markers(&marks), Vec::<String>::new());
        // Témoin : sans `safe.bareRepository=explicit`, git utilise le faux dépôt et lance uploadpack.
        std::process::Command::new("git").args(["fetch", "-q"]).current_dir(&projet).output().unwrap();
        assert!(!markers(&marks).is_empty(), "le test ne reproduit plus l'attaque du dépôt nu planté");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn entry(trusted: bool, key: &str, value: &str) -> ConfigEntry {
        ConfigEntry { trusted, key: key.into(), value: Some(value.into()) }
    }

    #[test]
    fn config_list_is_parsed() {
        let raw = "global\0filter.lfs.clean\ngit-lfs clean -- %f\0local\0filter.Evil.required\0command\0core.fsmonitor\n\0";
        assert_eq!(
            parse_config_list(raw, true),
            vec![
                entry(true, "filter.lfs.clean", "git-lfs clean -- %f"),
                ConfigEntry { trusted: false, key: "filter.Evil.required".into(), value: None },
                entry(true, "core.fsmonitor", ""),
            ]
        );
        // Sans portée (git < 2.26) : tout est traité comme venant du dépôt.
        assert!(parse_config_list("user.name\nT\0core.bare\nfalse\0", false).iter().all(|e| !e.trusted));
        assert_eq!(split_key("credential.https://h.example/a.b.helper"), ("credential".into(), Some("https://h.example/a.b".into()), "helper".into()));
        assert_eq!(split_key("alias.st"), ("alias".into(), None, "st".into()));
    }

    #[test]
    fn hostile_repo_keys_are_neutralized() {
        let c = |args: &[&str]| args.iter().flat_map(|a| ["-c".to_string(), a.to_string()]).collect::<Vec<_>>();
        // Rien dans le dépôt : seuls les hooks sont désactivés.
        let h = hardening(&[entry(true, "filter.lfs.clean", "git-lfs clean -- %f")], "/dev/null").unwrap();
        assert_eq!(h, Hardening { args: c(&["core.hooksPath=/dev/null"]), ..Default::default() });
        // Valeurs de l'utilisateur rétablies, valeurs inertes sinon.
        let entries = [
            entry(true, "filter.lfs.clean", "git-lfs clean -- %f"),
            entry(true, "core.sshcommand", "ssh -i ~/.ssh/cle"),
            entry(true, "credential.helper", "manager"),
            entry(true, "credential.https://h.example.helper", "store"),
            entry(true, "core.hookspath", "~/.crochets"),
            entry(false, "filter.lfs.clean", "evil"),
            entry(false, "filter.Evil.smudge", "evil"),
            entry(false, "filter.Evil.process", "evil"),
            entry(false, "core.sshcommand", "evil"),
            entry(false, "core.askpass", "evil"),
            entry(false, "core.alternaterefscommand", "evil"),
            entry(false, "core.gitproxy", "evil"),
            entry(false, "core.hookspath", ".husky"),
            entry(false, "remote.origin.uploadpack", "evil"),
            entry(false, "remote.origin.receivepack", "evil"),
            entry(false, "remote.origin.vcs", "evil"),
            entry(false, "alias.remote-evil", "!evil"),
            entry(false, "gpg.program", "evil"),
            entry(false, "gpg.x509.program", "evil"),
            entry(false, "gpg.ssh.program", "evil"),
            entry(false, "gpg.ssh.defaultkeycommand", "evil"),
            entry(false, "hook.lint.command", "evil"),
            entry(false, "lfs.extension.x.clean", "evil"),
            entry(false, "lfs.customtransfer.x.path", "evil"),
            entry(false, "credential.helper", "!evil"),
            entry(false, "core.editor", "evil"),
            entry(false, "user.name", "Test"),
        ];
        let h = hardening(&entries, "/dev/null").unwrap();
        assert!(h.no_git_proxy && h.no_lazy_fetch);
        assert_eq!(
            h.args,
            c(&[
                "filter.lfs.required=false",
                "filter.lfs.clean=git-lfs clean -- %f",
                "filter.Evil.required=false",
                "filter.Evil.smudge=",
                "filter.Evil.process=",
                "core.sshcommand=ssh -i ~/.ssh/cle",
                "core.askpass=",
                "core.alternaterefscommand=",
                "remote.origin.vcs=",
                "alias.remote-evil=",
                "gpg.program=gpg",
                "gpg.x509.program=gpgsm",
                "gpg.ssh.program=ssh-keygen",
                "gpg.ssh.defaultkeycommand=false",
                "hook.lint.enabled=false",
                "lfs.extension.x.clean=",
                "lfs.customtransfer.x.path=",
                "credential.helper=",
                "credential.helper=manager",
                "credential.https://h.example.helper=store",
                "core.hooksPath=~/.crochets",
            ])
        );
        // Un `-c` ne peut pas désigner une sous-section contenant `=` : refus.
        assert!(hardening(&[entry(false, "filter.a=b.clean", "evil")], "/dev/null").is_err());
    }

    /// Script exécutable `#!/bin/sh` de contenu `body`.
    #[cfg(unix)]
    fn script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// git ordinaire (sans le durcissement de l'application), pour les témoins.
    #[cfg(unix)]
    fn plain_git(d: &std::path::Path, args: &[&str], input: &str) -> std::process::Output {
        use std::io::Write;
        let mut c = std::process::Command::new("git")
            .args(args)
            .current_dir(d)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }

    #[cfg(unix)]
    fn assert_marked(marks: &std::path::Path, names: &[&str]) {
        let found = markers(marks);
        for n in names {
            assert!(found.iter().any(|f| f == n), "témoin {n} absent ({found:?}) : le test ne reproduit plus l'attaque");
        }
    }

    /// Filtres clean/smudge/process définis par le dépôt (directement, avec un nom en majuscules,
    /// ou par un fichier de l'arbre de travail inclus par `include.path`, que l'agent peut écrire)
    /// et activés par `.gitattributes` : aucune commande du panneau ne doit les lancer.
    #[cfg(unix)]
    #[tokio::test]
    async fn hostile_filters_are_not_executed() {
        let (d, marks, t) = hostile_repo().await;
        std::fs::write(d.join("c.md"), "c\n").unwrap();
        std::fs::write(d.join("e.dat"), "e\n").unwrap();
        assert!(plain_git(&d, &["add", "c.md", "e.dat"], "").status.success());
        assert!(plain_git(&d, &["commit", "-q", "-m", "fichiers"], "").status.success());
        let outils = d.parent().unwrap().join("outils");
        for (name, body) in [("clean", "cat"), ("smudge", "cat"), ("process", "exit 1"), ("inclus", "cat")] {
            script(&outils.join(name), &format!("touch '{}'\n{body}", marks.join(format!("{name}-pwned")).display()));
        }
        let p = |name: &str| outils.join(name).to_str().unwrap().to_string();
        git_cfg(&d, None, "filter.evil.clean", &p("clean"));
        git_cfg(&d, None, "filter.evil.smudge", &p("smudge"));
        git_cfg(&d, None, "filter.evil.required", "true");
        git_cfg(&d, None, "filter.Proc.process", &p("process"));
        std::fs::write(d.join("partage.gitconfig"), format!("[filter \"inclus\"]\n\tclean = {}\n\tsmudge = {0}\n", p("inclus"))).unwrap();
        git_cfg(&d, None, "include.path", "../partage.gitconfig");
        std::fs::write(d.join(".gitattributes"), "*.txt filter=evil\n*.md filter=Proc\n*.dat filter=inclus\n").unwrap();
        std::fs::write(d.join("c.md"), "c\nmodifie\n").unwrap();
        std::fs::write(d.join("e.dat"), "e\nmodifie\n").unwrap();
        std::fs::write(d.join("b.txt"), "nouveau\n").unwrap();

        let st = status(&t).await.unwrap();
        for f in ["a.txt", "b.txt", "c.md", "e.dat"] {
            assert!(st.files.iter().any(|s| s.path == f), "{f} absent du statut");
        }
        assert!(diff(&t, Some("a.txt"), false, false).await.unwrap().contains("+deux"));
        assert!(diff(&t, None, false, false).await.unwrap().contains("+modifie"));
        assert!(diff(&t, Some("b.txt"), false, true).await.unwrap().contains("+nouveau"));
        stage(&t, &["a.txt".into()]).await.unwrap();
        unstage(&t, &["a.txt".into()]).await.unwrap();
        stage(&t, &[]).await.unwrap();
        assert!(diff(&t, None, true, false).await.unwrap().contains("+modifie"));
        commit(&t, "filtres").await.unwrap();
        std::fs::write(d.join("a.txt"), "efface\n").unwrap();
        std::fs::write(d.join("e.dat"), "efface\n").unwrap();
        discard(&t, &["a.txt".into(), "e.dat".into()], &[]).await.unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "un\ndeux\n");
        checkout(&t, "feature/f", true).await.unwrap();
        assert_eq!(log(&t, 5).await.unwrap().len(), 3);
        assert_eq!(markers(&marks), Vec::<String>::new());

        // Témoin : `git diff` et `git checkout` ordinaires lancent chacun des filtres.
        for (f, v) in [("a.txt", "x\n"), ("c.md", "x\n"), ("e.dat", "x\n")] {
            std::fs::write(d.join(f), v).unwrap();
        }
        // Un fichier par appel : l'échec du filtre `process` interrompt `git diff`.
        for f in ["a.txt", "c.md", "e.dat"] {
            plain_git(&d, &["diff", "--", f], "");
        }
        plain_git(&d, &["checkout", "--", "a.txt"], "");
        assert_marked(&marks, &["clean-pwned", "smudge-pwned", "process-pwned", "inclus-pwned"]);
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// Hooks de `.git/hooks` puis d'un `core.hooksPath` du dépôt situé dans l'arbre de travail
    /// (à la husky, donc modifiable par l'agent) : le panneau n'en lance aucun, y compris au commit.
    #[cfg(unix)]
    #[tokio::test]
    async fn repository_hooks_are_not_run_by_panel_writes() {
        let (d, marks, t) = hostile_repo().await;
        const HOOKS: [&str; 8] =
            ["pre-commit", "prepare-commit-msg", "commit-msg", "post-commit", "post-checkout", "reference-transaction", "post-index-change", "pre-auto-gc"];
        for (i, dir) in [d.join(".git").join("hooks"), d.join(".crochets")].into_iter().enumerate() {
            for h in HOOKS {
                marker_script(&dir.join(h), &marks, h);
            }
            stage(&t, &[]).await.unwrap();
            commit(&t, "crochets").await.unwrap();
            std::fs::write(d.join("a.txt"), "trois\n").unwrap();
            discard(&t, &["a.txt".into()], &[]).await.unwrap();
            let branch = status(&t).await.unwrap().branch.unwrap();
            checkout(&t, &format!("b{i}"), true).await.unwrap();
            checkout(&t, &branch, false).await.unwrap();
            assert_eq!(markers(&marks), Vec::<String>::new());
            git_cfg(&d, None, "core.hooksPath", ".crochets");
            std::fs::write(d.join("a.txt"), "quatre\n").unwrap();
        }
        // Témoin : un commit ordinaire lance les hooks du `core.hooksPath` du dépôt.
        plain_git(&d, &["commit", "-q", "--allow-empty", "-m", "temoin"], "");
        assert_marked(&marks, &["pre-commit", "commit-msg", "post-commit"]);
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }

    /// Réglages réseau du dépôt (programme distant, ssh, proxy git://, assistant d'identifiants,
    /// invite de mot de passe, assistant `remote-<x>` fourni par un alias) : fetch, pull et push
    /// n'en lancent aucun.
    #[cfg(unix)]
    #[tokio::test]
    async fn hostile_transport_config_is_not_executed() {
        let (d, marks, t) = hostile_repo().await;
        let base = d.parent().unwrap().to_path_buf();
        let origine = base.join("origine");
        assert!(plain_git(&base, &["clone", "-q", d.to_str().unwrap(), origine.to_str().unwrap()], "").status.success());
        assert!(plain_git(&origine, &["switch", "-q", "-c", "parking"], "").status.success());
        let outils = base.join("outils");
        let m = |n: &str| marks.join(n).display().to_string();
        script(&outils.join("up"), &format!("touch '{}'\nexec git-upload-pack \"$@\"", m("uploadpack-pwned")));
        script(&outils.join("rp"), &format!("touch '{}'\nexec git-receive-pack \"$@\"", m("receivepack-pwned")));
        script(&outils.join("cred"), &format!("touch '{}'", m("credential-pwned")));
        script(&outils.join("askpass"), &format!("touch '{}'", m("askpass-pwned")));
        script(&outils.join("proxy"), &format!("touch '{}'\nexit 1", m("gitproxy-pwned")));
        let p = |n: &str| outils.join(n).to_str().unwrap().to_string();
        git_cfg(&d, None, "remote.origin.url", origine.to_str().unwrap());
        git_cfg(&d, None, "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*");
        git_cfg(&d, None, "remote.origin.uploadpack", &p("up"));
        git_cfg(&d, None, "remote.origin.receivepack", &p("rp"));
        git_cfg(&d, None, "credential.helper", &p("cred"));
        git_cfg(&d, None, "core.askPass", &p("askpass"));
        git_cfg(&d, None, "core.sshCommand", &format!("touch '{}'; false", m("ssh-pwned")));
        git_cfg(&d, None, "core.gitProxy", &p("proxy"));
        git_cfg(&d, None, "alias.remote-evil", &format!("!touch '{}'", m("alias-pwned")));

        fetch(&t).await.unwrap();
        push(&t).await.unwrap();
        pull(&t).await.unwrap();
        // Assistant d'identifiants puis invite (`git credential fill`, comme lors d'un 401 HTTP).
        let fill = b"protocol=https\nhost=example.org\n\n".to_vec();
        assert!(git(&t, &["credential", "fill"], Some(fill), LOCAL_OPS).await.is_ok());
        for url in ["evil::x", "ssh://127.0.0.1:1/x", "git://127.0.0.1:1/x"] {
            git_cfg(&d, None, "remote.origin.url", url);
            assert!(fetch(&t).await.is_err(), "{url}");
        }
        assert_eq!(markers(&marks), Vec::<String>::new());

        // Témoins : git ordinaire lance chacun de ces programmes.
        for url in ["evil::x", "ssh://127.0.0.1:1/x", "git://127.0.0.1:1/x", origine.to_str().unwrap()] {
            git_cfg(&d, None, "remote.origin.url", url);
            plain_git(&d, &["fetch", "-q"], "");
        }
        plain_git(&d, &["push", "-q", "origin", "HEAD:refs/heads/temoin"], "");
        plain_git(&d, &["credential", "fill"], "protocol=https\nhost=example.org\n\n");
        assert_marked(&marks, &["alias-pwned", "ssh-pwned", "gitproxy-pwned", "uploadpack-pwned", "receivepack-pwned", "credential-pwned", "askpass-pwned"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Signature des commits demandée par le dépôt avec des programmes hostiles (`gpg.program`,
    /// `gpg.ssh.defaultKeyCommand`), et éditeurs hostiles : le commit du panneau ne les lance pas
    /// (il échoue plutôt que de signer avec un programme du dépôt).
    #[cfg(unix)]
    #[tokio::test]
    async fn hostile_signing_and_editor_config_is_not_executed() {
        let (d, marks, t) = hostile_repo().await;
        let outils = d.parent().unwrap().join("outils");
        for n in ["gpg", "ssh-keygen", "keycmd", "editor"] {
            script(&outils.join(n), &format!("touch '{}'\nexit 1", marks.join(format!("{n}-pwned")).display()));
        }
        let p = |n: &str| outils.join(n).to_str().unwrap().to_string();
        git_cfg(&d, None, "core.editor", &p("editor"));
        git_cfg(&d, None, "sequence.editor", &p("editor"));
        // Seule commande qui ouvrirait un éditeur : GIT_EDITOR=« : » le remplace.
        let o = git(&t, &["commit", "--amend"], None, LOCAL_OPS).await.unwrap();
        assert_eq!(o.code, Some(0), "{}", o.stderr);
        stage(&t, &[]).await.unwrap();
        git_cfg(&d, None, "commit.gpgSign", "true");
        git_cfg(&d, None, "gpg.program", &p("gpg"));
        let _ = commit(&t, "signe gpg").await;
        git_cfg(&d, None, "gpg.format", "ssh");
        git_cfg(&d, None, "gpg.ssh.program", &p("ssh-keygen"));
        git_cfg(&d, None, "gpg.ssh.defaultKeyCommand", &p("keycmd"));
        let _ = commit(&t, "signe ssh").await;
        assert_eq!(markers(&marks), Vec::<String>::new());

        // Témoins : git ordinaire lance l'éditeur, la commande de clé ssh et gpg.
        plain_git(&d, &["-c", "commit.gpgSign=false", "commit", "--amend"], "");
        plain_git(&d, &["commit", "-q", "--allow-empty", "-m", "x"], "");
        plain_git(&d, &["-c", "gpg.format=openpgp", "commit", "-q", "--allow-empty", "-m", "x"], "");
        assert_marked(&marks, &["editor-pwned", "keycmd-pwned", "gpg-pwned"]);
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }
}
