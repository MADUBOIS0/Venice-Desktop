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
/// `diff.external` et les `textconv` sont neutralisés par [`DIFF_SAFE`] sur chaque diff.
///
/// Les hooks (pre-commit, post-checkout, pre-push…) restent volontairement actifs : seules des
/// actions lancées par l'utilisateur les déclenchent, et on ne peut les installer qu'en écrivant
/// dans `.git/`, ce que les outils de l'agent refusent. Même chose pour les filtres clean/smudge
/// (`filter.*`), qu'aucune option globale ne permet de désactiver.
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
const DIFF_SAFE: [&str; 2] = ["--no-ext-diff", "--no-textconv"];

async fn git(t: &Target, args: &[&str], stdin: Option<Vec<u8>>, timeout: Duration) -> R<crate::ssh::Output> {
    let mut full: Vec<String> = GLOBAL_ARGS.iter().map(|s| s.to_string()).collect();
    full.extend(args.iter().map(|s| s.to_string()));
    let env = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"), ("LC_ALL", "C")];
    t.exec_program("git", &full, stdin, &env, timeout).await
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
    let o = git(t, &["status", "--porcelain=v1", "-b", "-z", "--untracked-files=all"], None, LOCAL_OPS).await?;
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
    let args = if paths.is_empty() { vec!["reset", "-q"] } else { with_paths(&["reset", "-q"], paths) };
    match run(t, &args, None, LOCAL_OPS).await {
        Ok(_) => Ok(()),
        // Dépôt sans commit : pas de HEAD pour reset.
        Err(_) => {
            let args = if paths.is_empty() { vec!["rm", "-r", "-q", "--cached", "."] } else { with_paths(&["rm", "-r", "-q", "--cached"], paths) };
            run(t, &args, None, LOCAL_OPS).await.map(|_| ())
        }
    }
}

/// Annule les modifications locales : restaure les fichiers suivis, supprime les non suivis.
pub async fn discard(t: &Target, tracked: &[String], untracked: &[String]) -> R<()> {
    if !tracked.is_empty() {
        run(t, &with_paths(&["checkout", "-q"], tracked), None, LOCAL_OPS).await?;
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

pub async fn push(t: &Target) -> R<String> {
    let st = status(t).await?;
    let o = if st.upstream.is_some() {
        git(t, &["push"], None, NETWORK_OPS).await?
    } else {
        git(t, &["push", "-u", "origin", "HEAD"], None, NETWORK_OPS).await?
    };
    if o.code == Some(0) {
        Ok(o.stderr.trim().to_string())
    } else {
        Err(friendly(o.stderr.trim()))
    }
}

pub async fn pull(t: &Target) -> R<String> {
    let o = git(t, &["pull", "--ff-only"], None, NETWORK_OPS).await?;
    if o.code == Some(0) {
        Ok(format!("{}{}", o.stdout_text().trim(), o.stderr.trim()))
    } else {
        Err(friendly(o.stderr.trim()))
    }
}

pub async fn fetch(t: &Target) -> R<()> {
    run(t, &["fetch", "--prune"], None, NETWORK_OPS).await.map(|_| ())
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
    let args = if create { vec!["switch", "-c", branch] } else { vec!["switch", branch] };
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

    /// Sous-module dont la config (dans `.git/modules`) porte un fsmonitor hostile : `git status`
    /// descend dans le sous-module, les `-c` doivent y être transmis (GIT_CONFIG_PARAMETERS).
    #[cfg(unix)]
    #[tokio::test]
    async fn submodule_fsmonitor_is_not_executed() {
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
        std::fs::write(d.join("lib").join("f.txt"), "modifie\n").unwrap();
        let fsm = d.parent().unwrap().join("fsmonitor.sh");
        marker_script(&fsm, &marks, "submodule-fsmonitor-pwned");
        git_cfg(&d.join("lib"), None, "core.fsmonitor", fsm.to_str().unwrap());
        let st = status(&t).await.unwrap();
        assert!(st.files.iter().any(|f| f.path == "lib"), "{:?}", st.files.iter().map(|f| &f.path).collect::<Vec<_>>());
        assert!(diff(&t, None, false, false).await.is_ok());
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
}
