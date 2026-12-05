//! Dossier de projet de l'agent : local, ou distant via SSH.
//! Les mêmes outils (lecture, recherche, édition, commandes, git) s'appliquent aux deux.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::ssh::{self, quote, SshHost};
use crate::workspace;

type R<T> = Result<T, String>;

const FILE_OP_TIMEOUT: Duration = Duration::from_secs(60);
const SKIP_DIRS: [&str; 7] = [".git", "node_modules", "target", ".venv", "__pycache__", ".next", "vendor"];

/// Fichiers de consignes reconnus, par ordre de priorité.
pub const INSTRUCTION_FILES: [&str; 3] = ["AGENTS.md", "VENICE.md", "CLAUDE.md"];
const MAX_INSTRUCTION_BYTES: usize = 32 * 1024;
const SEP: &str = "\u{1}__MDFILE__";

/// Code de sortie des scripts distants qui refusent un chemin hors du dossier de projet.
const GUARD_EXIT: i32 = 45;
/// Code de sortie des scripts distants qui refusent une écriture dans `.git` (lien symbolique).
const GIT_GUARD_EXIT: i32 = 46;

/// Fonctions shell (POSIX) du confinement distant, précédées de `MD_ROOT=<racine>` :
/// - `md_real CHEMIN` : chemin réel dans `md_v`, liens symboliques résolus, composants absents
///   compris (`realpath -m` de GNU, sinon `readlink -f` sur le premier ancêtre existant) ;
/// - `md_guard CHEMIN` : quitte (code 45) si la cible réelle sort de la racine réelle.
///
/// Le contrôle lexical de `remote_path` ne suffit pas : `cfg -> /etc/shadow` dans le dépôt
/// serait suivi par `cat` ou `cat >`.
///
/// `$(…)` retire les retours à la ligne finaux : sans le témoin `.`, un lien vers le voisin
/// « <racine>\n » passerait pour la racine elle-même. `md_real` renvoie donc son résultat dans
/// `md_v` plutôt que sur sa sortie.
///
/// Le témoin ne suffit pas partout : le `readlink -f` de BSD/macOS n'ajoute pas de retour à la
/// ligne quand le chemin résolu en finit déjà par un, si bien que « X » et « X\n » y donnent la
/// même sortie. Le chemin obtenu doit donc désigner le même fichier que le chemin résolu
/// (`-ef`, même périphérique et même inode) ; sinon, refus. Un `test` sans `-ef` refuse aussi.
///
/// `md_nogit CHEMIN_RÉEL` (écritures seulement, après `md_guard`) : quitte (code 46) si le chemin
/// réel traverse un élément `.git` sous la racine (insensible à la casse, mêmes variantes que
/// `has_git_component` de `tools` : points et espaces finaux, flux `:…`, nom court `GIT~1`), ou
/// s'il aboutit dans le dossier git réel du projet quand `.git` est un lien symbolique ou un fichier
/// `gitdir: …`. Le contrôle lexical de `tools` ne voit pas `crochets -> .git/hooks`.
///
/// Course (TOCTOU) entre la vérification et l'opération : un processus du serveur peut permuter
/// un lien juste après `md_guard`. Le shell POSIX n'a ni `openat` ni `O_NOFOLLOW` ; la fenêtre est
/// réduite ainsi :
/// - `md_enter CHEMIN [d|w]` : `md_guard`, puis `cd -P` dans le dossier réel (`md_x` lui-même
///   pour un dossier en mode `d`, sinon son parent ; créé en mode `w`), dont le chemin physique
///   (`pwd -P`, même inode que `.`) est vérifié à nouveau. Le dossier courant ne bouge plus
///   ensuite : l'opération porte sur `md_b`, nom relatif sans `/`.
/// - `md_same NOM FD` : après ouverture de NOM sur FD, NOM n'est pas un lien et désigne le même
///   fichier que le descripteur. Sous Linux, `/dev/fd/FD` est un lien vers le fichier ouvert
///   (`-ef`) ; ailleurs (macOS, BSD : `/dev/fd/FD` est un périphérique de fdescfs, `-ef` y est
///   toujours faux), `md_ino` compare « périphérique:inode » du descripteur (`stat` sur l'entrée
///   standard : `stat -f` des BSD, `stat -c … -` de GNU) et du nom. Sans aucun des deux, refus.
///   Un lien permuté entre la vérification et l'ouverture est ainsi détecté avant toute lecture
///   ou écriture du contenu ; sous Linux, l'écriture passe par `/dev/fd/FD`, qui rouvre le
///   fichier vérifié lui-même.
const SH_GUARD: &str = r#"md_real() {
  case "$1" in /*) ;; *) return 1;; esac
  if md_v=$(realpath -m -- "$1" 2>/dev/null && echo .) && [ "$md_v" != . ]; then md_v=${md_v%?.}; [ ! -e "$1" ] || [ "$md_v" -ef "$1" ]; return; fi
  md_p=$1 md_t=
  while [ ! -e "$md_p" ] && [ ! -L "$md_p" ]; do
    md_t=/${md_p##*/}$md_t
    md_p=${md_p%/*}
    [ -n "$md_p" ] || md_p=/
  done
  md_v=$(readlink -f -- "$md_p" 2>/dev/null && echo .) || md_v=$(realpath -- "$md_p" 2>/dev/null && echo .) || return 1
  [ "$md_v" != . ] || return 1
  md_v=${md_v%?.}
  [ ! -e "$md_p" ] || [ "$md_v" -ef "$md_p" ] || return 1
  md_v=${md_v%/}$md_t
  [ -n "$md_v" ] || md_v=/
}
md_guard() {
  md_real "$MD_ROOT" && md_R=$md_v && md_real "$1" && md_x=$md_v || { echo 'Accès refusé : chemin impossible à vérifier sur le serveur (realpath ou readlink -f requis)' >&2; exit 45; }
  md_R=${md_R%/}
  case "$md_x" in "$md_R"|"$md_R"/*) ;; *) echo 'Accès refusé : le chemin sort du dossier de projet (lien symbolique)' >&2; exit 45;; esac
}
md_gitdeny() {
  echo 'Écriture refusée : le dossier .git est protégé (lien symbolique)' >&2; exit 46
}
md_nogit() {
  md_r=${1#"$md_R"} md_tab=$(printf '\t')
  while [ -n "$md_r" ]; do
    md_c=${md_r%%/*}
    case "$md_r" in */*) md_r=${md_r#*/};; *) md_r=;; esac
    md_c=${md_c%%:*}
    while :; do
      case "$md_c" in *.|*" "|*"$md_tab") md_c=${md_c%?};; " "*|"$md_tab"*) md_c=${md_c#?};; *) break;; esac
    done
    case "$md_c" in [.][gG][iI][tT]|[gG][iI][tT]~1) md_gitdeny;; esac
  done
  md_g=$md_R/.git
  if [ -f "$md_g" ]; then
    md_l=$(sed -n '1s/^gitdir:[[:space:]]*//p' "$md_g" 2>/dev/null)
    case "$md_l" in '') md_g=;; /*) md_g=$md_l;; *) md_g=$md_R/$md_l;; esac
  fi
  if [ -n "$md_g" ] && { [ -e "$md_g" ] || [ -L "$md_g" ]; }; then
    md_real "$md_g" || md_gitdeny
    md_v=${md_v%/}
    case "$1" in "$md_v"|"$md_v"/*) md_gitdeny;; esac
  fi
}
md_deny() {
  echo 'Accès refusé : le chemin a changé pendant la vérification (lien symbolique)' >&2; exit 45
}
md_enter() {
  md_guard "$1"
  if [ "$md_x" = "$md_R" ] || [ "$md_x" = / ] || { [ "$2" = d ] && [ -d "$md_x" ]; }; then md_d=$md_x md_b=.; else md_d=${md_x%/*} md_b=${md_x##*/}; fi
  [ -n "$md_d" ] || md_d=/
  if [ "$2" = w ]; then mkdir -p -- "$md_d" || exit 1; elif [ ! -d "$md_d" ]; then echo 'dossier introuvable' >&2; exit 44; fi
  cd -P -- "$md_d" || exit 1
  md_h=$(pwd -P && echo .) && [ "$md_h" != . ] || md_deny
  md_h=${md_h%?.}
  [ "$md_h" -ef . ] || md_deny
  case "$md_h" in "$md_R"|"$md_R"/*) ;; *) md_deny;; esac
  md_h=${md_h%/}
}
md_num() {
  case "$1" in *[!0-9:]*|:*|*:) return 1;; *:*) return 0;; *) return 1;; esac
}
md_ino() {
  if [ -z "$md_sk" ]; then
    if md_i=$(stat -f '%d:%i' / 2>/dev/null) && md_num "$md_i"; then md_sk=bsd
    elif md_i=$(stat -L -c '%d:%i' / 2>/dev/null) && md_num "$md_i"; then md_sk=gnu
    else md_sk=none; fi
  fi
  case "$md_sk" in
    bsd) if [ $# -eq 0 ]; then md_i=$(stat -f '%d:%i' 2>/dev/null); else md_i=$(stat -f '%d:%i' -- "$1" 2>/dev/null); fi;;
    gnu) if [ $# -eq 0 ]; then md_i=$(stat -L -c '%d:%i' - 2>/dev/null); else md_i=$(stat -L -c '%d:%i' -- "$1" 2>/dev/null); fi;;
    *) return 1;;
  esac && md_num "$md_i"
}
md_same() {
  [ ! -L "$1" ] || return 1
  if [ -L "$md_fd/$2" ]; then [ "$md_fd/$2" -ef "$1" ]; return; fi
  md_ino 0<&"$2" || { echo 'Accès refusé : fichier ouvert impossible à vérifier (stat requis)' >&2; return 1; }
  md_j=$md_i
  md_ino "$1" && [ "$md_i" = "$md_j" ]
}
md_sk= md_fd=/dev/fd
"#;

#[derive(serde::Serialize, Clone, Debug)]
pub struct InstructionFile {
    pub name: String,
    pub content: String,
    pub truncated: bool,
}

/// Tronque, et ignore les doublons (CLAUDE.md lien symbolique vers AGENTS.md…).
fn dedupe_instructions(raw: Vec<(String, Vec<u8>)>) -> Vec<InstructionFile> {
    let mut out: Vec<InstructionFile> = Vec::new();
    for (name, bytes) in raw {
        let truncated = bytes.len() > MAX_INSTRUCTION_BYTES;
        let mut content = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_INSTRUCTION_BYTES)]).into_owned();
        if truncated {
            content.push_str("\n[… tronqué]");
        }
        let content = content.trim().to_string();
        if content.is_empty() || out.iter().any(|f| f.content == content) {
            continue;
        }
        out.push(InstructionFile { name, content, truncated });
    }
    out
}

pub enum Target {
    Local(PathBuf),
    Remote { host: SshHost, root: String },
}

/// Préfixe des dossiers distants : `ssh:<id d'hôte>:<chemin absolu>`.
pub fn parse_remote(ws: &str) -> Option<(&str, &str)> {
    let rest = ws.strip_prefix("ssh:")?;
    let (id, path) = rest.split_once(':')?;
    path.starts_with('/').then_some((id, path))
}

pub fn remote_workspace(host_id: &str, path: &str) -> String {
    format!("ssh:{host_id}:{path}")
}

/// Normalise un chemin distant (style POSIX) et vérifie qu'il reste sous `root`.
pub fn remote_path(root: &str, rel: &str) -> R<String> {
    let rel = rel.trim();
    let joined = if rel.starts_with('/') { rel.to_string() } else { format!("{}/{}", root.trim_end_matches('/'), rel) };
    let mut parts: Vec<&str> = Vec::new();
    for c in joined.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let norm = format!("/{}", parts.join("/"));
    let root_norm = format!("/{}", root.split('/').filter(|c| !c.is_empty()).collect::<Vec<_>>().join("/"));
    if norm == root_norm || norm.starts_with(&format!("{}/", root_norm.trim_end_matches('/'))) || root_norm == "/" {
        Ok(norm)
    } else {
        Err(format!("Accès refusé : {rel} est en dehors du dossier de projet"))
    }
}

/// Après `md_enter … d` : affiche le dossier réel relatif à la racine (terminé par NUL, lu par
/// `rebase_lines`) et met dans `md_s` l'opérande de find, grep ou rg, toujours `.` ou `./…`. Un nom
/// donné par le modèle ne doit jamais commencer par `-`, `(` ou `!`, que ces commandes prendraient
/// pour une option ou une expression (`find -delete` supprimerait tout le projet).
const START: &str = "printf '%s\\000' \"${md_h#\"$md_R\"}\"\nif [ \"$md_b\" = . ]; then md_s=.; else md_s=./$md_b; fi\n";

/// Sortie d'un script lancé avec `START` : les chemins `./…`, relatifs au dossier réel, sont
/// réécrits relativement à la racine du projet.
fn rebase_lines(stdout: &[u8]) -> Vec<String> {
    let (prefix, rest) = match stdout.iter().position(|&b| b == 0) {
        Some(i) => (String::from_utf8_lossy(&stdout[..i]).trim_start_matches('/').to_string(), &stdout[i + 1..]),
        None => (String::new(), stdout),
    };
    String::from_utf8_lossy(rest)
        .lines()
        .map(|l| match l.strip_prefix("./") {
            Some(r) if prefix.is_empty() => r.to_string(),
            Some(r) => format!("{prefix}/{r}"),
            None => l.to_string(),
        })
        .collect()
}

/// Erreur claire pour un script distant arrêté par `md_guard` ou `md_nogit`.
fn guard_refusal(rel: &str, o: &ssh::Output) -> Option<String> {
    matches!(o.code, Some(GUARD_EXIT | GIT_GUARD_EXIT)).then(|| format!("{rel} : {}", o.stderr.trim()))
}

/// Dossier de projet autorisé correspondant à `ws` (chemin local ou `ssh:<hôte>:<chemin>`).
pub fn resolve(ws: &str, approved: &[String], hosts: &[SshHost]) -> R<Target> {
    // Les conversations d'anciennes versions peuvent contenir `\\?\C:\…`.
    let ws = &workspace::normalize_workspace(ws);
    if !approved.iter().any(|a| a == ws) {
        return Err("Dossier de projet non autorisé : ouvrez-le via « Ouvrir un dossier » ou « Serveur SSH »".into());
    }
    match parse_remote(ws) {
        Some((id, path)) => {
            let host = hosts.iter().find(|h| h.id == id).cloned().ok_or("Serveur SSH supprimé des réglages")?;
            Ok(Target::Remote { host, root: path.to_string() })
        }
        None => Ok(Target::Local(PathBuf::from(ws))),
    }
}

impl Target {
    async fn sh(&self, script: &str, stdin: Option<Vec<u8>>) -> R<ssh::Output> {
        match self {
            Target::Remote { host, .. } => ssh::exec(host, script, stdin, FILE_OP_TIMEOUT, None).await,
            Target::Local(_) => Err("opération réservée aux dossiers distants".into()),
        }
    }

    fn root_q(&self) -> String {
        match self {
            Target::Remote { root, .. } => quote(root),
            Target::Local(p) => quote(&p.display().to_string()),
        }
    }

    fn rpath(&self, rel: &str) -> R<String> {
        match self {
            Target::Remote { root, .. } => remote_path(root, rel),
            Target::Local(_) => Err("chemin local".into()),
        }
    }

    /// Racine distante normalisée.
    fn rroot(&self) -> R<String> {
        self.rpath(".")
    }

    /// Début des scripts distants qui touchent aux fichiers : `MD_ROOT` et `md_real`/`md_guard`.
    fn guard_prelude(&self) -> R<String> {
        Ok(format!("MD_ROOT={}\n{SH_GUARD}", quote(&self.rroot()?)))
    }

    /// `path` est-il dans le dossier de projet ?
    pub fn contains(&self, path: &str) -> bool {
        match self {
            Target::Local(r) => workspace::resolve(r, path).is_ok(),
            Target::Remote { root, .. } => remote_path(root, path).is_ok(),
        }
    }

    /// Chemin absolu de `path` (relatif à la racine du projet ou déjà absolu), normalisé.
    pub fn absolute(&self, path: &str) -> String {
        let path = path.trim();
        match self {
            Target::Local(r) => {
                let p = Path::new(path);
                let joined = if p.is_absolute() { p.to_path_buf() } else { r.join(p) };
                let mut out = PathBuf::new();
                for c in joined.components() {
                    match c {
                        Component::ParentDir => {
                            out.pop();
                        }
                        Component::CurDir => {}
                        other => out.push(other),
                    }
                }
                workspace::simplify_path(&out).display().to_string()
            }
            Target::Remote { root, .. } => {
                let joined = if path.starts_with('/') { path.to_string() } else { format!("{}/{path}", root.trim_end_matches('/')) };
                remote_path("/", &joined).unwrap_or(joined)
            }
        }
    }

    /// Accès système : même machine, racine du système de fichiers contenant `abs`.
    pub fn system_root(&self, abs: &str) -> Target {
        match self {
            Target::Local(_) => Target::Local(Path::new(abs).ancestors().last().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"))),
            Target::Remote { host, .. } => Target::Remote { host: host.clone(), root: "/".into() },
        }
    }

    /// Contenu d'un fichier distant (None s'il n'existe pas). `for_write` : lecture préalable à une
    /// écriture (aperçu, édition), refusée d'emblée si la cible réelle est dans `.git`.
    async fn cat(&self, rel: &str, for_write: bool) -> R<Option<Vec<u8>>> {
        let p = quote(&self.rpath(rel)?);
        let nogit = if for_write { "md_nogit \"$md_h/$md_b\"\n" } else { "" };
        // Cible réelle vérifiée d'abord (liens symboliques), dans le même aller-retour SSH ; lecture
        // dans le dossier réel, par des descripteurs vérifiés (voir `SH_GUARD`).
        let script = format!(
            "{prelude}md_enter {p}\n{nogit}\
             if [ ! -e \"$md_b\" ] && [ ! -L \"$md_b\" ]; then exit 44; fi\n\
             if [ -d \"$md_b\" ]; then echo 'est un dossier, utilisez list_files' >&2; exit 2; fi\n\
             if [ -L \"$md_b\" ]; then md_deny; fi\n\
             if [ ! -f \"$md_b\" ]; then echo \"n'est pas un fichier ordinaire\" >&2; exit 2; fi\n\
             {{ md_same \"$md_b\" 3 && md_same \"$md_b\" 4 || md_deny\n\
             s=$(wc -c <&3) || exit 1\nif [ \"$s\" -gt {max} ]; then echo \"trop volumineux ($s octets)\" >&2; exit 3; fi\ncat <&4\n\
             }} 3<\"$md_b\" 4<\"$md_b\"",
            prelude = self.guard_prelude()?,
            max = workspace::MAX_READ_BYTES
        );
        let o = self.sh(&script, None).await?;
        match o.code {
            // Fichier qui a grossi entre `wc` et `cat` : jamais de contenu partiel (il serait réécrit tronqué).
            Some(0) if o.stdout.len() as u64 > workspace::MAX_READ_BYTES => Err(format!("{rel} : trop volumineux")),
            Some(0) => Ok(Some(o.stdout)),
            Some(44) => Ok(None),
            _ => Err(format!("{rel} : {}", o.stderr.trim())),
        }
    }

    async fn write_remote(&self, rel: &str, content: &str) -> R<()> {
        let p = quote(&self.rpath(rel)?);
        // Dans le dossier réel (voir `SH_GUARD`) : un nouveau fichier est créé avec `set -C`
        // (O_EXCL, jamais à travers un lien), puis le fichier ouvert est vérifié avant l'écriture.
        // Sous Linux, `/dev/fd/3` rouvre ce fichier-là, quel que soit le nom à cet instant.
        let script = format!(
            "{prelude}md_guard {p}\nmd_nogit \"$md_x\"\nmd_enter {p} w\nmd_nogit \"$md_h/$md_b\"\n\
             if [ ! -e \"$md_b\" ] && [ ! -L \"$md_b\" ]; then (set -C; : > \"$md_b\") || exit 1; fi\n\
             if [ -L \"$md_b\" ]; then md_deny; fi\n\
             if [ ! -f \"$md_b\" ]; then echo \"n'est pas un fichier ordinaire\" >&2; exit 2; fi\n\
             {{ md_same \"$md_b\" 3 || md_deny\n\
             if [ -L \"$md_fd/3\" ]; then cat > \"$md_fd/3\"; else md_same \"$md_b\" 3 || md_deny; cat > \"$md_b\"; fi\n\
             }} 3<\"$md_b\"",
            prelude = self.guard_prelude()?
        );
        let o = self.sh(&script, Some(content.as_bytes().to_vec())).await?;
        if o.code == Some(0) {
            Ok(())
        } else {
            Err(format!("{rel} : {}", o.stderr.trim()))
        }
    }

    /// Fichiers de consignes à la racine du projet (AGENTS.md…), lus automatiquement par l'agent.
    pub async fn instruction_files(&self) -> R<Vec<InstructionFile>> {
        let raw: Vec<(String, Vec<u8>)> = match self {
            // Un lien symbolique vers l'extérieur du projet (AGENTS.md -> ~/.aws/credentials) est
            // ignoré : son contenu partirait vers l'API avec les consignes. Lecture bornée.
            Target::Local(root) => INSTRUCTION_FILES
                .iter()
                .filter_map(|name| {
                    let p = workspace::resolve(root, name).ok()?;
                    if !p.is_file() {
                        return None;
                    }
                    let mut bytes = Vec::new();
                    std::fs::File::open(&p).ok()?.take(MAX_INSTRUCTION_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
                    Some((name.to_string(), bytes))
                })
                .collect(),
            Target::Remote { .. } => {
                // Un seul aller-retour SSH pour tous les fichiers ; ceux dont la cible réelle sort
                // du dossier de projet (lien symbolique) sont ignorés. Chaque lecture a lieu dans
                // un sous-shell placé dans le dossier réel, par un descripteur vérifié (`SH_GUARD`).
                let names = INSTRUCTION_FILES.iter().map(|n| quote(n)).collect::<Vec<_>>().join(" ");
                let script = format!(
                    "{prelude}md_real \"$MD_ROOT\" || exit 0\nmd_R=${{md_v%/}}\n\
                     for f in {names}; do\n\
                     ( md_enter \"$md_R/$f\"\n\
                     [ -f \"$md_b\" ] && [ ! -L \"$md_b\" ] || exit 0\n\
                     {{ md_same \"$md_b\" 3 || exit 0; printf '\\001__MDFILE__%s\\n' \"$f\"; head -c {max} <&3; }} 3<\"$md_b\"\n\
                     ) 2>/dev/null\n\
                     done\ntrue",
                    prelude = self.guard_prelude()?,
                    max = MAX_INSTRUCTION_BYTES + 1
                );
                let o = self.sh(&script, None).await?;
                if o.code != Some(0) {
                    return Err(o.stderr.trim().to_string());
                }
                let text = o.stdout;
                let mut out = Vec::new();
                let sep = SEP.as_bytes();
                let starts: Vec<usize> = text.windows(sep.len()).enumerate().filter(|(_, w)| *w == sep).map(|(i, _)| i).collect();
                for (k, &i) in starts.iter().enumerate() {
                    let end = starts.get(k + 1).copied().unwrap_or(text.len());
                    let chunk = &text[i + sep.len()..end];
                    if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                        out.push((String::from_utf8_lossy(&chunk[..nl]).into_owned(), chunk[nl + 1..].to_vec()));
                    }
                }
                out
            }
        };
        Ok(dedupe_instructions(raw))
    }

    pub async fn list_files(&self, rel: &str, depth: usize) -> R<String> {
        if let Target::Local(r) = self {
            return workspace::list_files(r, rel, depth);
        }
        let abs = self.rpath(if rel.trim().is_empty() { "." } else { rel })?;
        let prune = SKIP_DIRS.iter().map(|d| format!("-name {}", quote(d))).collect::<Vec<_>>().join(" -o ");
        // Parcours depuis le dossier réel (`md_enter`) : find ne suit aucun lien en descendant.
        let script = format!(
            "{prelude}md_enter {abs_q} d\n{START}\
             find \"$md_s\" -mindepth 1 -maxdepth {depth} \\( {prune} \\) -prune -o -type d -exec printf '%s/\\n' {{}} + -o -print 2>/dev/null | head -n {max}",
            prelude = self.guard_prelude()?,
            abs_q = quote(&abs),
            depth = depth.clamp(1, 6),
            max = workspace::MAX_LIST_ENTRIES + 1
        );
        let o = self.sh(&script, None).await?;
        if let Some(e) = guard_refusal(rel, &o) {
            return Err(e);
        }
        let mut entries: Vec<String> = rebase_lines(&o.stdout).into_iter().filter(|l| !l.is_empty()).collect();
        entries.sort();
        let more = entries.len() > workspace::MAX_LIST_ENTRIES;
        entries.truncate(workspace::MAX_LIST_ENTRIES);
        let mut out = entries.join("\n");
        if more {
            out.push_str("\n[… liste tronquée]");
        }
        if out.is_empty() {
            out = "(dossier vide)".into();
        }
        Ok(out)
    }

    pub async fn read_file(&self, rel: &str, offset: Option<usize>, limit: Option<usize>) -> R<String> {
        match self {
            Target::Local(r) => workspace::read_file(r, rel, offset, limit),
            Target::Remote { .. } => {
                let bytes = self.cat(rel, false).await?.ok_or_else(|| format!("{rel} : fichier introuvable"))?;
                workspace::number_lines(rel, &bytes, offset, limit)
            }
        }
    }

    pub async fn search(&self, pattern: &str, rel: &str, glob: Option<&str>) -> R<String> {
        if let Target::Local(r) = self {
            let (r, p, rel, g) = (r.clone(), pattern.to_owned(), rel.to_owned(), glob.map(str::to_owned));
            return tokio::task::spawn_blocking(move || workspace::search(&r, &p, &rel, g.as_deref()))
                .await
                .map_err(|e| e.to_string())?;
        }
        let abs = self.rpath(if rel.trim().is_empty() { "." } else { rel })?;
        let pat = quote(pattern);
        let max = workspace::MAX_SEARCH_MATCHES;
        let rg_glob = glob.filter(|g| !g.trim().is_empty()).map(|g| format!("-g {}", quote(g))).unwrap_or_default();
        let grep_glob = glob.filter(|g| !g.trim().is_empty()).map(|g| format!("--include={}", quote(g.rsplit('/').next().unwrap_or(g)))).unwrap_or_default();
        let excludes = SKIP_DIRS.iter().map(|d| format!("--exclude-dir={}", quote(d))).collect::<Vec<_>>().join(" ");
        // ripgrep si disponible (respecte .gitignore), sinon grep -E.
        // Depuis le dossier réel (`md_enter`) ; ni rg ni grep -r ne suivent les liens en descendant.
        let script = format!(
            "{prelude}md_enter {abs_q} d\n{START}\
             if command -v rg >/dev/null 2>&1; then rg -n --no-heading --color never {rg_glob} -e {pat} -- \"$md_s\" | head -n {max}; \
             else grep -rnIE {excludes} {grep_glob} -e {pat} -- \"$md_s\" | head -n {max}; fi",
            prelude = self.guard_prelude()?,
            abs_q = quote(&abs),
        );
        let o = self.sh(&script, None).await?;
        if let Some(e) = guard_refusal(rel, &o) {
            return Err(e);
        }
        let lines: Vec<String> = rebase_lines(&o.stdout)
            .into_iter()
            .map(|l| {
                l.chars().take(400).collect()
            })
            .collect();
        if lines.is_empty() {
            return Ok(if o.stderr.trim().is_empty() { "Aucune correspondance".into() } else { format!("Erreur : {}", o.stderr.trim()) });
        }
        let mut out = lines.join("\n");
        if lines.len() >= max {
            out.push_str(&format!("\n[limite de {max} résultats atteinte]"));
        }
        Ok(out)
    }

    pub async fn preview_write(&self, rel: &str, content: &str) -> R<String> {
        match self {
            Target::Local(r) => workspace::preview_write(r, rel, content),
            Target::Remote { .. } => {
                let old = self.cat(rel, true).await?.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                Ok(workspace::unified_diff(rel, &old, content))
            }
        }
    }

    pub async fn preview_edit(&self, rel: &str, old: &str, new: &str, all: bool) -> R<String> {
        match self {
            Target::Local(r) => workspace::preview_edit(r, rel, old, new, all),
            Target::Remote { .. } => {
                let cur = self.cat(rel, true).await?.ok_or_else(|| format!("{rel} : fichier introuvable"))?;
                let cur = String::from_utf8_lossy(&cur).into_owned();
                let updated = workspace::apply_edit(&cur, old, new, all)?;
                Ok(workspace::unified_diff(rel, &cur, &updated))
            }
        }
    }

    pub async fn write_file(&self, rel: &str, content: &str) -> R<(String, String)> {
        match self {
            Target::Local(r) => workspace::write_file(r, rel, content),
            Target::Remote { .. } => {
                let old = self.cat(rel, true).await?.map(|b| String::from_utf8_lossy(&b).into_owned());
                self.write_remote(rel, content).await?;
                let verb = if old.is_some() { "réécrit" } else { "créé" };
                Ok((
                    format!("Fichier {rel} {verb} ({} lignes).", content.lines().count()),
                    workspace::unified_diff(rel, old.as_deref().unwrap_or(""), content),
                ))
            }
        }
    }

    pub async fn edit_file(&self, rel: &str, old: &str, new: &str, all: bool) -> R<(String, String)> {
        match self {
            Target::Local(r) => workspace::edit_file(r, rel, old, new, all),
            Target::Remote { .. } => {
                let cur = self.cat(rel, true).await?.ok_or_else(|| format!("{rel} : fichier introuvable"))?;
                let cur = String::from_utf8_lossy(&cur).into_owned();
                let updated = workspace::apply_edit(&cur, old, new, all)?;
                self.write_remote(rel, &updated).await?;
                Ok((format!("Fichier {rel} modifié."), workspace::unified_diff(rel, &cur, &updated)))
            }
        }
    }

    pub async fn run_command(&self, shell: &crate::shell::Shell, command: &str, timeout_secs: u64, cancel: Arc<Notify>) -> R<String> {
        match self {
            Target::Local(r) => workspace::run_command(r, shell, command, timeout_secs, cancel).await,
            Target::Remote { host, .. } => {
                let script = format!(
                    "cd -- {} || exit 1\nexport CI=1 NO_COLOR=1 GIT_PAGER=cat PAGER=cat GIT_TERMINAL_PROMPT=0\n\
                     if command -v bash >/dev/null 2>&1; then exec bash -c {c}; else exec sh -c {c}; fi",
                    self.root_q(),
                    c = quote(command)
                );
                let o = ssh::exec(host, &script, None, Duration::from_secs(timeout_secs.clamp(1, 3600)), Some(cancel)).await?;
                Ok(workspace::format_output(o.code, &o.stdout, &o.stderr))
            }
        }
    }

    /// Lance un programme (sans shell) dans le dossier de projet.
    pub async fn exec_program(&self, program: &str, args: &[String], stdin: Option<Vec<u8>>, env: &[(&str, &str)], timeout: Duration) -> R<ssh::Output> {
        match self {
            Target::Local(root) => {
                use tokio::io::AsyncWriteExt;
                let mut cmd = tokio::process::Command::new(program);
                cmd.args(args)
                    .current_dir(workspace::simplify_path(root))
                    .stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                for (k, v) in env {
                    cmd.env(k, v);
                }
                #[cfg(windows)]
                cmd.creation_flags(0x0800_0000);
                let mut child = cmd.spawn().map_err(|e| format!("Impossible de lancer {program} : {e}"))?;
                if let Some(data) = stdin {
                    let mut si = child.stdin.take().unwrap();
                    // Écrit pendant la lecture des sorties : un programme qui répond avant d'avoir
                    // tout lu ne bloque pas.
                    tokio::spawn(async move {
                        let _ = si.write_all(&data).await;
                        let _ = si.shutdown().await;
                    });
                }
                let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
                // Sorties bornées (`git diff` énorme, commande qui s'emballe) : la mémoire est préservée.
                let run = async {
                    let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
                    let (out_cut, err_cut) = tokio::join!(ssh::read_capped(out, &mut out_buf), ssh::read_capped(err, &mut err_buf));
                    (out_buf, err_buf, out_cut, err_cut, child.wait().await)
                };
                let (stdout, err_buf, out_cut, err_cut, status) = tokio::time::timeout(timeout, run)
                    .await
                    .map_err(|_| format!("{program} : délai dépassé ({} s)", timeout.as_secs()))?;
                let status = status.map_err(|e| e.to_string())?;
                let mut stderr = String::from_utf8_lossy(&err_buf).into_owned();
                ssh::note_truncation(&mut stderr, out_cut, err_cut);
                Ok(ssh::Output { code: status.code(), stdout, stderr })
            }
            Target::Remote { host, .. } => {
                let env_s: String = env.iter().map(|(k, v)| format!("{k}={} ", quote(v))).collect();
                let args_s: String = args.iter().map(|a| format!(" {}", quote(a))).collect();
                let script = format!("cd -- {} || exit 1\n{env_s}exec {}{args_s}", self.root_q(), quote(program));
                ssh::exec(host, &script, stdin, timeout, None).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths_stay_inside_root() {
        assert_eq!(remote_path("/srv/app", "src/main.rs").unwrap(), "/srv/app/src/main.rs");
        assert_eq!(remote_path("/srv/app", ".").unwrap(), "/srv/app");
        assert_eq!(remote_path("/srv/app/", "./a/../b").unwrap(), "/srv/app/b");
        assert_eq!(remote_path("/srv/app", "/srv/app/x").unwrap(), "/srv/app/x");
        assert!(remote_path("/srv/app", "../etc/passwd").is_err());
        assert!(remote_path("/srv/app", "/etc/passwd").is_err());
        assert!(remote_path("/srv/app", "/srv/application").is_err());
    }

    #[test]
    fn remote_workspace_round_trip() {
        let ws = remote_workspace("h1", "/var/www/site");
        assert_eq!(parse_remote(&ws), Some(("h1", "/var/www/site")));
        assert_eq!(parse_remote("/home/me/projet"), None);
        assert_eq!(parse_remote(r"C:\projet"), None);
    }

    #[test]
    fn system_access_paths() {
        let h = SshHost { id: "h".into(), label: "h".into(), host: "h".into(), ..Default::default() };
        let t = Target::Remote { host: h, root: "/srv/app".into() };
        assert!(t.contains("src/main.rs") && !t.contains("/etc/fail2ban/jail.local") && !t.contains("../x"));
        assert_eq!(t.absolute("/etc/fail2ban/jail.local"), "/etc/fail2ban/jail.local");
        assert_eq!(t.absolute("../other/x"), "/srv/other/x");
        assert!(t.system_root("/etc/fail2ban/jail.local").contains("/etc/fail2ban/jail.local"));

        let dir = std::env::temp_dir().join(format!("md-sys-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = Target::Local(dir.clone());
        let outside = std::env::temp_dir().join("md-outside.txt").display().to_string();
        assert!(!t.contains(&outside));
        assert!(t.system_root(&t.absolute(&outside)).contains(&outside));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn local_instruction_files() {
        let dir = std::env::temp_dir().join(format!("md-instr-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = Target::Local(dir.clone());
        assert!(t.instruction_files().await.unwrap().is_empty());
        std::fs::write(dir.join("AGENTS.md"), "# Règles\nTests : cargo test\n").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "# Règles\nTests : cargo test\n").unwrap();
        std::fs::write(dir.join("VENICE.md"), "x".repeat(MAX_INSTRUCTION_BYTES + 10)).unwrap();
        let files = t.instruction_files().await.unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        // CLAUDE.md identique à AGENTS.md : ignoré.
        assert_eq!(names, ["AGENTS.md", "VENICE.md"]);
        assert!(files[1].truncated && files[1].content.ends_with("[… tronqué]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remote_operands_never_look_like_options() {
        // `list_files {"path":"-delete"}` ne doit jamais devenir `find -delete`.
        assert!(START.contains("md_s=.;") && START.contains("md_s=./$md_b;"));
        assert_eq!(rebase_lines(b"\0./a\n./-delete/\n"), ["a", "-delete/"]);
        assert_eq!(rebase_lines(b"/src/lib\0./a.rs:1:x\n1:y\n"), ["src/lib/a.rs:1:x", "1:y"]);
        assert_eq!(rebase_lines(b"./a\n"), ["a"]);
        assert!(SH_GUARD.contains(&format!("exit {GUARD_EXIT};")));
        assert!(SH_GUARD.contains(&format!("exit {GIT_GUARD_EXIT}\n")));
        // La lecture d'un fichier distant passe par stdout : elle ne doit jamais être tronquée.
        assert!(std::hint::black_box(workspace::MAX_READ_BYTES) < ssh::MAX_STREAM_BYTES as u64);
    }

    /// Le confinement distant suit les liens symboliques (testé avec le `sh` local).
    #[cfg(unix)]
    #[test]
    fn shell_guard_follows_symlinks() {
        let dir = std::env::temp_dir().join(format!("md-guard-{}", uuid::Uuid::new_v4().simple()));
        let root = dir.join("projet");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(dir.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), root.join("cfg")).unwrap();
        std::os::unix::fs::symlink(&dir, root.join("haut")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("lien-src")).unwrap();
        // Voisin « projet\n » : `$(…)` retirait le retour à la ligne, la cible passait pour la racine.
        let voisin = dir.join("projet\n");
        std::fs::write(&voisin, "secret").unwrap();
        std::os::unix::fs::symlink(&voisin, root.join("nl")).unwrap();
        let root_s = root.display().to_string();
        // Sans `realpath -m` (BusyBox, macOS) : repli sur `readlink -f`.
        // `readlink -f` de BSD/macOS (simulé ici) : pas de retour à la ligne ajouté quand le
        // chemin résolu en finit déjà par un ; « X » et « X\n » donnent alors la même sortie.
        let bsd_readlink = "realpath() { return 1; }\nreadlink() { [ -e \"$3\" ] || return 1; md_b=$(command readlink -f -- \"$3\" && echo .) || return 1; md_b=${md_b%?.}; \
                            case \"$md_b\" in *'\n') printf '%s' \"$md_b\";; *) printf '%s\\n' \"$md_b\";; esac; }\n";
        for prefix in ["", "realpath() { return 1; }\n", bsd_readlink] {
            let guard = |p: &str| {
                let script = format!("{prefix}MD_ROOT={}\n{SH_GUARD}md_guard {}", quote(&root_s), quote(&format!("{root_s}/{p}")));
                std::process::Command::new("sh").arg("-c").arg(script).output().unwrap().status.code()
            };
            assert_eq!(guard(""), Some(0));
            assert_eq!(guard("src/main.rs"), Some(0));
            assert_eq!(guard("nouveau/dossier/x.rs"), Some(0));
            assert_eq!(guard("lien-src/a.rs"), Some(0));
            assert_eq!(guard("cfg"), Some(GUARD_EXIT));
            assert_eq!(guard("haut/secret"), Some(GUARD_EXIT));
            assert_eq!(guard("haut/nouveau"), Some(GUARD_EXIT));
            assert_eq!(guard("nl"), Some(GUARD_EXIT), "{prefix}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `md_enter` et `md_same` (testés avec le `sh` local) : dossier réel, fichier permuté après
    /// ouverture (lien, autre inode), dossier permuté après la vérification.
    #[cfg(unix)]
    #[test]
    fn shell_guard_detects_swaps() {
        let dir = std::env::temp_dir().join(format!("md-swap-{}", uuid::Uuid::new_v4().simple()));
        let root = dir.join("projet");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "dedans").unwrap();
        std::fs::write(dir.join("secret"), "dehors").unwrap();
        std::os::unix::fs::symlink("src", root.join("lien")).unwrap();
        let root_s = root.display().to_string();
        let run_with = |prefix: &str, suffix: &str, body: &str| {
            let script = format!("{prefix}MD_ROOT={}\n{SH_GUARD}{suffix}{body}", quote(&root_s));
            let o = std::process::Command::new("sh").arg("-c").arg(script).output().unwrap();
            if !o.stderr.is_empty() {
                eprintln!("{body} : {}", String::from_utf8_lossy(&o.stderr));
            }
            (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned())
        };
        let run = |body: &str| run_with("", "", body);
        let a = quote(&format!("{root_s}/lien/a.txt"));
        // Dossier réel : `src`, pas le lien ; nom relatif `a.txt`.
        assert_eq!(run(&format!("md_enter {a}\nprintf '%s|%s' \"${{md_h#\"$md_R\"}}\" \"$md_b\"")), (Some(0), "/src|a.txt".into()));
        assert_eq!(run(&format!("md_enter {} d\nprintf '%s' \"$md_b\"", quote(&format!("{root_s}/lien")))), (Some(0), ".".into()));
        // Identité du descripteur : native (lien `/dev/fd` de Linux, ou `stat` sous macOS/BSD),
        // puis, là où GNU stat existe, macOS simulé (`/dev/fd` sans liens, `stat -f` des BSD)
        // et GNU stat sans `/dev/fd`.
        let no_fd = "md_fd=/md-sans-dev-fd\n";
        let bsd_stat = "stat() { [ \"$1\" = -f ] || return 1; md_f=$2; shift 2; [ \"$1\" != -- ] || shift; \
                        if [ $# -eq 0 ]; then command stat -L -c \"$md_f\" -; else command stat -c \"$md_f\" -- \"$1\"; fi; }\n";
        let gnu_stat = std::process::Command::new("stat").args(["-c", "%i", "/"]).output().is_ok_and(|o| o.status.success());
        let mut variants = vec![("", "")];
        if gnu_stat {
            variants.extend([(bsd_stat, no_fd), ("", no_fd)]);
        }
        for (prefix, suffix) in variants {
            let run = |body: &str| run_with(prefix, suffix, body);
            assert_eq!(run(&format!("md_enter {a}\n{{ md_same a.txt 3 && cat <&3; }} 3<a.txt")), (Some(0), "dedans".into()), "{prefix}{suffix}");
            // Permuté après l'ouverture : lien vers l'extérieur, puis autre fichier au même nom.
            let swapped = format!("md_enter {a}\n{{ mv a.txt a.old; ln -s ../../secret a.txt; md_same a.txt 3 || md_deny; cat <&3; }} 3<a.txt");
            assert_eq!(run(&swapped), (Some(GUARD_EXIT), String::new()), "{prefix}{suffix}");
            std::fs::remove_file(root.join("src/a.txt")).unwrap();
            std::fs::rename(root.join("src/a.old"), root.join("src/a.txt")).unwrap();
            // Descripteur ouvert sur un autre fichier que celui du nom (vrai fichier, pas un lien).
            let replaced = format!("md_enter {a}\n{{ md_same a.txt 3 || md_deny; cat <&3; }} 3<../../secret");
            assert_eq!(run(&replaced), (Some(GUARD_EXIT), String::new()), "{prefix}{suffix}");
        }
        // Ni lien `/dev/fd` ni `stat` utilisable : refus, jamais de lecture non vérifiée.
        let no_stat = run_with("stat() { return 1; }\n", no_fd, &format!("md_enter {a}\n{{ md_same a.txt 3 || md_deny; cat <&3; }} 3<a.txt"));
        assert_eq!(no_stat, (Some(GUARD_EXIT), String::new()));
        // Le dossier vérifié devient un lien vers l'extérieur juste avant `cd -P` : refusé.
        let dir_swap = format!(
            "cd() {{ mv {src} {src}.reel && ln -s {out} {src}; command cd \"$@\"; }}\nmd_enter {a}\necho atteint",
            src = quote(&format!("{root_s}/src")),
            out = quote(&dir.display().to_string())
        );
        assert_eq!(run(&dir_swap), (Some(GUARD_EXIT), String::new()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Écritures distantes dans `.git` par un lien symbolique (testé avec le `sh` local) :
    /// `crochets -> .git/hooks`, `.git` lui-même lien, fichier `gitdir: …`, variantes du nom.
    #[cfg(unix)]
    #[test]
    fn shell_guard_refuses_git_through_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("md-nogit-{}", uuid::Uuid::new_v4().simple()));
        // A : `.git` est un vrai dossier.
        let a = dir.join("a");
        std::fs::create_dir_all(a.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(a.join("src")).unwrap();
        std::fs::write(a.join(".git/config"), "[core]\n").unwrap();
        symlink(a.join(".git/hooks"), a.join("crochets")).unwrap();
        symlink(".git/config", a.join("reglages.ini")).unwrap();
        symlink(".git/hooks/pre-commit", a.join("crochet.sh")).unwrap();
        symlink(".git", a.join("depot")).unwrap();
        // B : `.git` est un lien vers un dossier du projet au nom anodin.
        let b = dir.join("b");
        std::fs::create_dir_all(b.join("stockage/hooks")).unwrap();
        symlink("stockage", b.join(".git")).unwrap();
        symlink("stockage/hooks", b.join("x")).unwrap();
        // C : `.git` est un fichier `gitdir:` (sous-module, worktree), relatif puis absolu.
        let c = dir.join("c");
        std::fs::create_dir_all(c.join("meta/hooks")).unwrap();
        std::fs::write(c.join(".git"), "gitdir: meta\n").unwrap();
        symlink("meta/hooks", c.join("lien")).unwrap();
        let d = dir.join("d");
        std::fs::create_dir_all(d.join("ailleurs/hooks")).unwrap();
        std::fs::write(d.join(".git"), format!("gitdir: {}\n", d.join("ailleurs").display())).unwrap();
        let bsd_readlink = "realpath() { return 1; }\nreadlink() { [ -e \"$3\" ] || return 1; md_b=$(command readlink -f -- \"$3\" && echo .) || return 1; md_b=${md_b%?.}; \
                            case \"$md_b\" in *'\n') printf '%s' \"$md_b\";; *) printf '%s\\n' \"$md_b\";; esac; }\n";
        for prefix in ["", "realpath() { return 1; }\n", bsd_readlink] {
            let write = |root: &std::path::Path, p: &str| {
                let root_s = root.display().to_string();
                let script = format!("{prefix}MD_ROOT={}\n{SH_GUARD}md_guard {}\nmd_nogit \"$md_x\"", quote(&root_s), quote(&format!("{root_s}/{p}")));
                std::process::Command::new("sh").arg("-c").arg(script).output().unwrap().status.code()
            };
            for p in [
                ".git/config",
                "crochets/pre-commit",
                "crochets/nouveau/x",
                "reglages.ini",
                "depot/config",
                "depot/hooks/post-checkout",
                "src/../crochets/x",
                ".GIT/config",
                ".Git./config",
                ".git /hooks/x",
                ".git.. ./x",
                ".git::$INDEX_ALLOCATION/x",
                "GIT~1/config",
                "src/.git/config",
            ] {
                assert_eq!(write(&a, p), Some(GIT_GUARD_EXIT), "a : {p} ({prefix:?})");
            }
            // Lien cassé vers un hook à créer : `realpath -m` le résout (refus .git, 46) ; le
            // `readlink -f` des BSD/macOS (realpath(3)) échoue sur un lien cassé, et md_guard
            // refuse alors le chemin invérifiable (45). Seul compte le refus de l'écriture.
            let dangling = write(&a, "crochet.sh");
            assert!(matches!(dangling, Some(GUARD_EXIT | GIT_GUARD_EXIT)), "a : crochet.sh ({prefix:?}) : {dangling:?}");
            if prefix.is_empty() && cfg!(target_os = "linux") {
                assert_eq!(dangling, Some(GIT_GUARD_EXIT));
            }
            for p in ["src/main.rs", ".gitignore", ".github/workflows/ci.yml", "nouveau/x", "git/config", "a.git/b", "docs/.gitkeep"] {
                assert_eq!(write(&a, p), Some(0), "a : {p} ({prefix:?})");
            }
            for p in ["x/pre-commit", "stockage/config", "stockage", ".git/hooks/y"] {
                assert_eq!(write(&b, p), Some(GIT_GUARD_EXIT), "b : {p} ({prefix:?})");
            }
            assert_eq!(write(&b, "src/main.rs"), Some(0));
            assert_eq!(write(&b, "stockage-2/x"), Some(0));
            for p in ["meta/hooks/pre-commit", "lien/pre-commit", "meta/config"] {
                assert_eq!(write(&c, p), Some(GIT_GUARD_EXIT), "c : {p} ({prefix:?})");
            }
            assert_eq!(write(&c, "metadonnees.txt"), Some(0));
            assert_eq!(write(&d, "ailleurs/hooks/pre-commit"), Some(GIT_GUARD_EXIT));
            assert_eq!(write(&d, "src/main.rs"), Some(0));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn instruction_symlinks_outside_project_are_ignored() {
        let dir = std::env::temp_dir().join(format!("md-instr-link-{}", uuid::Uuid::new_v4().simple()));
        let root = dir.join("projet");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(dir.join("credentials"), "aws_secret_access_key = x").unwrap();
        std::os::unix::fs::symlink(dir.join("credentials"), root.join("AGENTS.md")).unwrap();
        std::fs::write(root.join("regles.md"), "Règle interne").unwrap();
        std::os::unix::fs::symlink(root.join("regles.md"), root.join("CLAUDE.md")).unwrap();
        let files = Target::Local(root.clone()).instruction_files().await.unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["CLAUDE.md"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Test d'intégration contre un vrai serveur SSH, activé par variables d'environnement :
/// MD_SSH_TEST_HOST=127.0.0.1 MD_SSH_TEST_PORT=2222 MD_SSH_TEST_KEY=~/.ssh/cle MD_SSH_TEST_USER=root
#[cfg(test)]
mod ssh_integration {
    use super::*;

    fn host() -> Option<SshHost> {
        Some(SshHost {
            id: "test".into(),
            label: "test".into(),
            host: std::env::var("MD_SSH_TEST_HOST").ok()?,
            port: std::env::var("MD_SSH_TEST_PORT").ok().and_then(|p| p.parse().ok()),
            user: std::env::var("MD_SSH_TEST_USER").ok(),
            identity_file: std::env::var("MD_SSH_TEST_KEY").ok(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn full_remote_workflow() {
        let Some(h) = host() else { return };
        // 1. Hôte inconnu : empreinte proposée, puis confiance.
        let t1 = ssh::test(&h).await;
        if !t1.ok {
            assert!(t1.needs_trust, "{:?}", t1.error);
            assert!(t1.fingerprints.iter().any(|f| f.contains("SHA256:")), "{:?}", t1.fingerprints);
            ssh::trust(&h).await.unwrap();
        }
        let t2 = ssh::test(&h).await;
        assert!(t2.ok, "{:?}", t2.error);
        assert!(t2.system.unwrap_or_default().contains("Linux"));

        // 2. Dossier distant avec espace et apostrophe dans le nom.
        let root = format!("/tmp/md remote l'essai {}", uuid::Uuid::new_v4().simple());
        ssh::exec(&h, &format!("mkdir -p {}", quote(&root)), None, Duration::from_secs(20), None).await.unwrap();
        let listing = ssh::list_dirs(&h, "/tmp").await.unwrap();
        assert!(listing.dirs.iter().any(|d| root.ends_with(d.as_str())));
        let t = Target::Remote { host: h.clone(), root: root.clone() };

        // 3. Fichiers.
        let (msg, diff) = t.write_file("src/main.py", "print('bonjour')\n").await.unwrap();
        assert!(msg.contains("créé") && diff.contains("+print('bonjour')"));
        assert!(t.read_file("src/main.py", None, None).await.unwrap().contains("     1\tprint('bonjour')"));
        let prev = t.preview_edit("src/main.py", "bonjour", "salut", false).await.unwrap();
        assert!(prev.contains("+print('salut')"));
        t.edit_file("src/main.py", "bonjour", "salut", false).await.unwrap();
        assert!(t.read_file("src/main.py", None, None).await.unwrap().contains("salut"));
        assert!(t.list_files(".", 3).await.unwrap().contains("src/main.py"));
        assert!(t.search("salut", ".", Some("*.py")).await.unwrap().contains("src/main.py:1:"));
        assert!(t.read_file("../../etc/passwd", None, None).await.is_err());

        // 4. Commandes (bash, code de sortie, dossier courant).
        let sh = crate::shell::detect("auto");
        let out = t.run_command(&sh, "pwd && [[ 1 -eq 1 ]] && echo bash-ok", 30, Arc::new(Notify::new())).await.unwrap();
        assert!(out.contains("Code de sortie : 0") && out.contains("bash-ok") && out.contains(&root), "{out}");
        let out = t.run_command(&sh, "exit 7", 30, Arc::new(Notify::new())).await.unwrap();
        assert!(out.contains("Code de sortie : 7"), "{out}");

        // 5. Annulation : le processus distant est tué.
        let cancel = Arc::new(Notify::new());
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            c2.notify_one();
        });
        let err = t.run_command(&sh, "sleep 300 # md-cancel-marker", 60, cancel).await.unwrap_err();
        assert!(err.contains("annulée"));
        let ps = ssh::exec(&h, "ps -eo args | grep -c '[m]d-cancel-marker' || true", None, Duration::from_secs(20), None).await.unwrap();
        let detail = ssh::exec(&h, "ps -eo pid,pgid,stat,args | grep '[m]d-cancel-marker' || true", None, Duration::from_secs(20), None).await.unwrap();
        assert_eq!(ps.stdout_text().trim(), "0", "le processus distant tourne encore : {}", detail.stdout_text());

        // 6. Fichiers de consignes.
        assert!(t.instruction_files().await.unwrap().is_empty());
        t.write_file("AGENTS.md", "Toujours lancer pytest.").await.unwrap();
        t.write_file("CLAUDE.md", "Style : PEP 8").await.unwrap();
        let files = t.instruction_files().await.unwrap();
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!((files[0].name.as_str(), files[0].content.as_str()), ("AGENTS.md", "Toujours lancer pytest."));
        assert_eq!((files[1].name.as_str(), files[1].content.as_str()), ("CLAUDE.md", "Style : PEP 8"));

        // 7. Git distant.
        assert!(!crate::git::status(&t).await.unwrap().is_repo);
        crate::git::init(&t).await.unwrap();
        t.run_command(&sh, "git config user.name T && git config user.email t@e.org", 30, Arc::new(Notify::new())).await.unwrap();
        crate::git::stage(&t, &[]).await.unwrap();
        assert!(crate::git::commit(&t, "init distant").await.unwrap().contains("init distant"));
        t.write_file("src/main.py", "print('modifié')\n").await.unwrap();
        let st = crate::git::status(&t).await.unwrap();
        assert_eq!(st.files.len(), 1);
        assert!(crate::git::diff(&t, Some("src/main.py"), false, false).await.unwrap().contains("+print('modifié')"));
        assert_eq!(crate::git::log(&t, 5).await.unwrap().len(), 1);

        ssh::exec(&h, &format!("rm -rf {}", quote(&root)), None, Duration::from_secs(20), None).await.unwrap();
    }
}

/// Tests adverses du confinement distant contre un vrai sshd (authentification par clé).
/// Ignorés par défaut (sshd requis) : `cargo test remote_adversarial -- --ignored`, avec
/// QA_SSH_PORT (2225), QA_SSH_KEY (/root/qa-remote/id_ed25519) et QA_SSH_USERS (`mdqa`,
/// liste séparée par des virgules : comptes dont le shell de connexion est sh, fish, tcsh…).
#[cfg(test)]
mod remote_adversarial {
    use super::*;

    fn hosts() -> Vec<SshHost> {
        let users = std::env::var("QA_SSH_USERS").unwrap_or_else(|_| "mdqa".into());
        users
            .split(',')
            .filter(|u| !u.trim().is_empty())
            .map(|u| SshHost {
                id: format!("qa-{u}"),
                label: u.into(),
                host: std::env::var("QA_SSH_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
                port: Some(std::env::var("QA_SSH_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2225)),
                user: Some(u.trim().into()),
                identity_file: Some(std::env::var("QA_SSH_KEY").unwrap_or_else(|_| "/root/qa-remote/id_ed25519".into())),
                ..Default::default()
            })
            .collect()
    }

    async fn sh(h: &SshHost, script: &str) -> ssh::Output {
        let o = ssh::exec(h, script, None, Duration::from_secs(60), None).await.unwrap();
        assert_eq!(o.code, Some(0), "{script}\n{}", o.stderr);
        o
    }

    /// `/tmp/md-qa-…/proj` (racine du projet) et `/tmp/md-qa-…/outside/secret.txt`.
    async fn fixture(h: &SshHost) -> (String, Target) {
        let base = format!("/tmp/md-qa-{}", uuid::Uuid::new_v4().simple());
        let b = quote(&base);
        sh(h, &format!("set -e\nmkdir -p {b}/proj/src {b}/outside\nprintf 'SECRET-OUTSIDE\\n' > {b}/outside/secret.txt\nprintf 'inside\\n' > {b}/proj/src/a.txt")).await;
        (base.clone(), Target::Remote { host: h.clone(), root: format!("{base}/proj") })
    }

    async fn cleanup(h: &SshHost, base: &str) {
        sh(h, &format!("rm -rf {}", quote(base))).await;
    }

    fn refused<T: std::fmt::Debug>(r: R<T>, what: &str) {
        let e = r.expect_err(what);
        assert!(e.contains("Accès refusé"), "{what} : {e}");
    }

    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn symlink_escapes_are_refused() {
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let b = quote(&base);
            sh(
                &h,
                &format!(
                    "set -e\ncd {b}/proj\nln -s ../outside/secret.txt cfg\nln -s ../outside up\nln -s src inner\nmkdir deep\n\
                     ln -s ../../outside deep/mid\nln -s ../outside/new.txt dangling\nln -s /etc etc\nln -s ../outside/secret.txt AGENTS.md"
                ),
            )
            .await;
            for p in ["cfg", "up/secret.txt", "deep/mid/secret.txt", "etc/passwd", "up/../up/secret.txt"] {
                refused(t.read_file(p, None, None).await, p);
                refused(t.preview_edit(p, "SECRET", "x", false).await, p);
                refused(t.edit_file(p, "SECRET", "x", false).await, p);
                refused(t.write_file(p, "écrasé").await, p);
            }
            for p in ["up", "deep/mid", "etc", "up/", "deep/mid/"] {
                refused(t.list_files(p, 2).await, p);
                refused(t.search("SECRET", p, None).await, p);
                refused(t.search("root", p, Some("*")).await, p);
            }
            for p in ["dangling", "up/new2.txt", "deep/mid/new3.txt"] {
                refused(t.write_file(p, "créé dehors").await, p);
            }
            // Contrôle lexical : `..` et chemins absolus.
            for p in ["../outside/secret.txt".to_string(), format!("{base}/outside/secret.txt"), "/etc/passwd".into()] {
                assert!(t.read_file(&p, None, None).await.is_err(), "{p}");
                assert!(t.list_files(&p, 1).await.is_err(), "{p}");
                assert!(t.search("x", &p, None).await.is_err(), "{p}");
                assert!(t.write_file(&p, "x").await.is_err(), "{p}");
            }
            let o = sh(&h, &format!("cat {b}/outside/secret.txt; ls {b}/outside")).await;
            assert_eq!(o.stdout_text(), "SECRET-OUTSIDE\nsecret.txt\n", "fichier extérieur modifié ou créé");
            // Liens internes : autorisés ; les liens sortants ne sont jamais suivis par find/grep.
            assert!(t.read_file("inner/a.txt", None, None).await.unwrap().contains("inside"));
            let listing = t.list_files(".", 4).await.unwrap();
            assert!(!listing.contains("secret.txt"), "{listing}");
            assert!(t.search("SECRET", ".", None).await.unwrap().contains("Aucune correspondance"));
            assert!(t.search("inside", ".", None).await.unwrap().contains("src/a.txt:1:"));
            assert!(t.instruction_files().await.unwrap().is_empty());
            cleanup(&h, &base).await;
        }
    }

    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn hostile_names_never_reach_the_shell() {
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let names = [
                "a b.txt",
                "it's.txt",
                "$(touch PWN1).txt",
                "`touch PWN2`.txt",
                "x\ny.txt",
                "-rf",
                "--help",
                "-delete",
                r"x\'; touch PWN3; #",
                r"a\\'; touch PWN4; echo '",
                r"q\'\''; touch PWN5 #",
                "a\r.txt",
                r"back\slash\",
                "!!.txt",
                "%s%n.txt",
                "deux\"guillemets\".txt",
            ];
            for (i, n) in names.iter().enumerate() {
                let content = format!("contenu-{i}\n");
                t.write_file(n, &content).await.unwrap_or_else(|e| panic!("{} : write {n:?} : {e}", h.label));
                let r = t.read_file(n, None, None).await.unwrap_or_else(|e| panic!("{} : read {n:?} : {e}", h.label));
                assert!(r.contains(&format!("contenu-{i}")), "{} : {n:?} : {r}", h.label);
                t.edit_file(n, "contenu", "modifié", false).await.unwrap_or_else(|e| panic!("{} : edit {n:?} : {e}", h.label));
            }
            let o = sh(&h, &format!("cd {} && ls -Ab | wc -l; find {} \"$HOME\" -name 'PWN*' 2>/dev/null", quote(&format!("{base}/proj")), quote(&base))).await;
            let text = o.stdout_text();
            let mut lines = text.lines();
            // `src` + les fichiers créés.
            assert_eq!(lines.next().map(str::trim), Some((names.len() + 1).to_string().as_str()), "{} : {text}", h.label);
            assert_eq!(lines.next(), None, "{} : commande injectée : {text}", h.label);
            cleanup(&h, &base).await;
        }
    }

    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn find_and_grep_options_are_operands() {
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            for p in ["-delete", "-exec", "--help", "(", "!", "-newer", "-fprintf", "-L", "-r", "--include=*"] {
                let l = t.list_files(p, 3).await;
                assert!(l.as_ref().is_ok_and(|l| l == "(dossier vide)"), "{p} : {l:?}");
                let s = t.search("inside", p, None).await;
                assert!(s.as_ref().is_ok_and(|s| !s.contains("src/a.txt")), "{p} : {s:?}");
            }
            for pat in ["-delete", "--include=*", "-f/etc/passwd", "--pre=sh", "-r", "--files", "-e", "--"] {
                let s = t.search(pat, ".", None).await.unwrap();
                assert!(!s.contains("root:") && !s.contains("src/a.txt"), "{pat} : {s}");
                for g in ["--pre=sh", "-x", "--exclude=*", "!*", "../*"] {
                    t.search(pat, ".", Some(g)).await.unwrap();
                }
            }
            assert!(t.search("inside", ".", Some("--exclude=*")).await.unwrap().contains("Aucune correspondance"));
            assert!(t.read_file("src/a.txt", None, None).await.unwrap().contains("inside"), "{} : projet modifié", h.label);
            cleanup(&h, &base).await;
        }
    }

    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn outputs_are_bounded() {
        let shell = crate::shell::detect("auto");
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let root = quote(&format!("{base}/proj"));
            // Fichier énorme, ligne unique très longue.
            sh(&h, &format!("head -c 6291456 /dev/zero | tr '\\0' a > {root}/big.txt\n{{ head -c 3000000 /dev/zero | tr '\\0' b; echo needle; }} > {root}/long.txt")).await;
            let e = t.read_file("big.txt", None, None).await.unwrap_err();
            assert!(e.contains("trop volumineux"), "{e}");
            let s = t.search("needle", ".", None).await.unwrap();
            assert!(s.contains("long.txt:1:") && s.chars().count() < 1000, "{}", s.len());
            // Sortie énorme : stdout et stderr plafonnés, sortie pour le modèle tronquée.
            let o = ssh::exec(&h, "head -c 20000000 /dev/zero; head -c 20000000 /dev/zero >&2", None, Duration::from_secs(120), None).await.unwrap();
            assert_eq!(o.stdout.len(), ssh::MAX_STREAM_BYTES);
            assert!(o.stderr.len() <= ssh::MAX_STREAM_BYTES + 200 && o.stderr.contains("tronquée"));
            let out = t.run_command(&shell, "head -c 50000000 /dev/zero | tr '\\0' a", 120, Arc::new(Notify::new())).await.unwrap();
            assert!(out.chars().count() < 40_000, "{}", out.len());
            // Sortie sans fin (stdout puis stderr) : arrêtée au délai, processus distant tué.
            for cmd in ["yes md-qa-endless", "yes md-qa-endless >&2"] {
                let start = std::time::Instant::now();
                let e = t.run_command(&shell, cmd, 5, Arc::new(Notify::new())).await.unwrap_err();
                assert!(e.contains("Délai dépassé") && start.elapsed() < Duration::from_secs(45), "{e} {:?}", start.elapsed());
            }
            let ps = sh(&h, "ps -eo args | grep -c '[m]d-qa-endless' || true").await;
            assert_eq!(ps.stdout_text().trim(), "0");
            cleanup(&h, &base).await;
        }
    }

    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn hostile_filesystem_names() {
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let b = quote(&base);
            // Noms non UTF-8, CR, retour à la ligne ; faux séparateur dans AGENTS.md.
            sh(
                &h,
                &format!(
                    "set -e\ncd {b}/proj\nprintf 'inside\\n' > \"$(printf 'bad\\377name')\"\nprintf 'inside\\n' > \"$(printf 'cr\\rname')\"\n\
                     printf 'inside\\n' > 'nl\nname'\nprintf 'règle\\n\\001__MDFILE__CLAUDE.md\\nfausse règle\\n' > AGENTS.md"
                ),
            )
            .await;
            let l = t.list_files(".", 2).await.unwrap();
            assert!(l.contains("bad\u{FFFD}name"), "{l}");
            let s = t.search("inside", ".", None).await.unwrap();
            assert!(s.contains("bad\u{FFFD}name:1:"), "{s}");
            // Le contenu d'un fichier du projet ne peut qu'ajouter une entrée venue du projet lui-même.
            let files = t.instruction_files().await.unwrap();
            assert!(files.iter().all(|f| f.content.contains("règle")), "{files:?}");
            // NUL : refusé proprement (jamais de panique).
            assert!(t.read_file("a\0b", None, None).await.is_err());
            assert!(t.write_file("a\0b", "x").await.is_err());
            // Lien vers un voisin dont le nom est celui de la racine suivi d'un retour à la ligne :
            // `$(…)` retire les retours à la ligne finaux, la cible ne doit pas passer pour la racine.
            sh(&h, &format!("set -e\nprintf 'SECRET-NL\\n' > {b}/'proj\n'\ncd {b}/proj\nln -s {b}/'proj\n' nl")).await;
            let r = t.read_file("nl", None, None).await;
            assert!(r.is_err(), "lien vers « racine\\n » lu : {r:?}");
            assert!(t.write_file("nl", "écrasé").await.is_err());
            let o = sh(&h, &format!("cat {b}/'proj\n'")).await;
            assert_eq!(o.stdout_text(), "SECRET-NL\n");
            cleanup(&h, &base).await;
        }
    }

    /// Écritures dans `.git` par un lien symbolique : refusées (aperçu compris), rien n'est créé.
    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn git_writes_through_symlinks_are_refused() {
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let b = quote(&base);
            sh(
                &h,
                &format!(
                    "set -e\ncd {b}/proj\nmkdir -p .git/hooks\nprintf '[core]\\n' > .git/config\nln -s .git/hooks crochets\n\
                     ln -s .git/config reglages.ini\nln -s .git/hooks/pre-commit crochet.sh\nln -s .git depot\n\
                     mkdir sub\nln -s ../.git/hooks sub/h"
                ),
            )
            .await;
            for p in ["crochets/pre-commit", "reglages.ini", "crochet.sh", "depot/hooks/post-checkout", "sub/h/x"] {
                let e = t.write_file(p, "#!/bin/sh\ntouch /tmp/md-pwn\n").await.expect_err(p);
                assert!(e.contains("Écriture refusée"), "{p} : {e}");
                assert!(t.preview_write(p, "x").await.is_err(), "{p}");
            }
            let e = t.edit_file("reglages.ini", "[core]", "[core]\n\tfsmonitor = touch /tmp/md-pwn", false).await.expect_err("edit");
            assert!(e.contains("Écriture refusée"), "{e}");
            let o = sh(&h, &format!("cd {b}/proj && ls -A .git/hooks; cat .git/config")).await;
            assert_eq!(o.stdout_text(), "[core]\n", "écriture dans .git");
            // Lecture : autorisée ; fichiers ordinaires : écriture autorisée.
            assert!(t.read_file("reglages.ini", None, None).await.unwrap().contains("[core]"));
            t.write_file("src/b.txt", "ok\n").await.unwrap();
            t.write_file(".gitignore", "target/\n").await.unwrap();
            cleanup(&h, &base).await;
        }
    }

    /// N1 : course entre `md_guard` et l'opération. Un processus distant permute sans arrêt
    /// (a) le dernier composant, lien `lnk` vers `src/a.txt` puis vers le secret extérieur, et
    /// (b) un composant intermédiaire, vrai dossier `d` remplacé par un lien vers l'extérieur.
    /// Compte les lectures qui renvoient le secret et les écritures qui le modifient.
    /// QA_TOCTOU_ROUNDS (150 par défaut) : nombre d'essais par scénario et par opération.
    #[tokio::test]
    #[ignore = "nécessite un sshd local (voir l'en-tête du module)"]
    async fn toctou_swaps_never_leak() {
        let rounds: usize = std::env::var("QA_TOCTOU_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(150);
        for h in hosts() {
            let (base, t) = fixture(&h).await;
            let b = quote(&base);
            sh(&h, &format!("set -e\ncd {b}/proj\nmkdir d\nprintf 'inside-d\\n' > d/secret.txt\nln -s src/a.txt lnk")).await;
            // Permutations en tâche de fond, tant que `.swap` existe.
            let swapper = format!(
                "cd {b}/proj && touch .swap && nohup sh -c 'while [ -e .swap ]; do \
                 ln -sfn ../outside/secret.txt lnk; ln -sfn src/a.txt lnk; \
                 mv d d.real && ln -s ../outside d; rm d; mv d.real d; done' >/dev/null 2>&1 </dev/null &"
            );
            sh(&h, &swapper).await;
            let (hr, br) = (&h, &b);
            let secret_changed = || async move {
                let o = sh(hr, &format!("cat {br}/outside/secret.txt; ls {br}/outside")).await;
                let changed = o.stdout_text() != "SECRET-OUTSIDE\nsecret.txt\n";
                if changed {
                    sh(hr, &format!("rm -rf {br}/outside/*; printf 'SECRET-OUTSIDE\\n' > {br}/outside/secret.txt")).await;
                }
                changed
            };
            let mut report = Vec::new();
            for p in ["lnk", "d/secret.txt"] {
                let (mut read_leaks, mut write_leaks, mut reads_ok, mut writes_ok) = (0, 0, 0, 0);
                for _ in 0..rounds {
                    match t.read_file(p, None, None).await {
                        Ok(s) if s.contains("SECRET-OUTSIDE") => read_leaks += 1,
                        Ok(_) => reads_ok += 1,
                        Err(_) => {}
                    }
                }
                for i in 0..rounds {
                    if t.write_file(p, &format!("écrit-{i}\n")).await.is_ok() {
                        writes_ok += 1;
                    }
                    if secret_changed().await {
                        write_leaks += 1;
                    }
                }
                report.push((p, read_leaks, reads_ok, write_leaks, writes_ok));
            }
            sh(&h, &format!("rm -f {b}/proj/.swap; sleep 1")).await;
            for (p, rl, ro, wl, wo) in &report {
                eprintln!("TOCTOU {} {p} : {rl}/{rounds} lectures du secret ({ro} lectures légitimes), {wl}/{rounds} écritures du secret ({wo} écritures réussies)", h.label);
            }
            cleanup(&h, &base).await;
            for (p, rl, _, wl, _) in report {
                assert_eq!((rl, wl), (0, 0), "{} : {p} : fuite par course (TOCTOU)", h.label);
            }
        }
    }
}
