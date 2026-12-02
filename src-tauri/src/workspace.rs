//! Outils du mode Code : lecture/écriture de fichiers et commandes, confinés au
//! dossier de projet choisi par l'utilisateur via la boîte de dialogue native.

use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ignore::WalkBuilder;
use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Notify;

use crate::shell::Shell;

type R<T> = Result<T, String>;

pub const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;
pub const MAX_LIST_ENTRIES: usize = 500;
pub const MAX_SEARCH_MATCHES: usize = 200;
const MAX_OUTPUT_CHARS: usize = 30_000;
/// Octets conservés par flux (stdout / stderr) d'une commande ; au-delà, la sortie est lue et jetée.
const MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

/// Retire le préfixe « verbatim » `\\?\` que `canonicalize()` ajoute sous Windows :
/// beaucoup de programmes (cmd.exe, scripts npm…) le refusent comme dossier courant.
pub fn simplify_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

/// Forme canonique d'un dossier de projet enregistré (chemins locaux sans préfixe `\\?\`).
pub fn normalize_workspace(ws: &str) -> String {
    if ws.starts_with("ssh:") {
        return ws.to_string();
    }
    simplify_path(Path::new(ws)).display().to_string()
}

/// Normalisation purement lexicale (`a/./b/../c` → `a/c`), valable même si le chemin n'existe pas.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Partage réseau (serveur, partage) d'un préfixe Windows UNC, en minuscules
/// (les noms UNC ne sont pas sensibles à la casse).
fn unc_share(prefix: Prefix<'_>) -> Option<(String, String)> {
    match prefix {
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            Some((server.to_string_lossy().to_lowercase(), share.to_string_lossy().to_lowercase()))
        }
        _ => None,
    }
}

/// Vrai si `p` commence par un préfixe Windows réseau ou de périphérique (`\\srv\partage`,
/// `\\?\UNC\…`, `\\.\…`, `\\?\GLOBALROOT\…`) qui n'est pas celui du dossier de projet.
/// Contrôle purement lexical : le simple fait d'interroger un tel chemin (`exists()`…)
/// déclenche une authentification SMB/WebDAV et divulgue le hachage NTLM de l'utilisateur,
/// il faut donc le refuser avant tout accès au système de fichiers.
/// Toujours faux hors Windows (aucun préfixe n'y est reconnu).
fn foreign_prefix(root: &Path, p: &Path) -> bool {
    let Some(Component::Prefix(pre)) = p.components().next() else { return false };
    let kind = pre.kind();
    if matches!(kind, Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return false;
    }
    let root_kind = match root.components().next() {
        Some(Component::Prefix(r)) => Some(r.kind()),
        _ => None,
    };
    match (unc_share(kind), root_kind.and_then(unc_share)) {
        (Some(a), Some(b)) => a != b,
        _ => root_kind != Some(kind),
    }
}

/// Résout un chemin relatif (ou absolu) en garantissant qu'il reste dans `root`,
/// y compris à travers les liens symboliques.
pub fn resolve(root: &Path, rel: &str) -> R<PathBuf> {
    let root = root.canonicalize().map_err(|e| format!("Dossier de projet introuvable : {e}"))?;
    let rel = rel.trim();
    let denied = || format!("Accès refusé : {rel} est en dehors du dossier de projet");
    let candidate = if rel.is_empty() || rel == "." {
        root.clone()
    } else {
        let p = Path::new(rel);
        if foreign_prefix(&root, p) {
            return Err(denied());
        }
        normalize(&if p.is_absolute() { p.to_path_buf() } else { root.join(p) })
    };
    // Chemins réseau / périphériques Windows : refus avant tout accès disque.
    if foreign_prefix(&root, &candidate) {
        return Err(denied());
    }
    // On remonte jusqu'au premier ancêtre existant pour suivre les liens symboliques.
    // `symlink_metadata` (et non `exists()`, qui suit les liens) : un lien symbolique
    // cassé n'est pas « absent ». Sinon il serait considéré comme un fichier à créer
    // dans le projet alors que `fs::write` suivrait le lien vers sa cible extérieure.
    let mut existing = candidate.as_path();
    let mut tail = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        tail.push(existing.file_name().ok_or("Chemin invalide")?.to_owned());
        existing = existing.parent().ok_or("Chemin invalide")?;
    }
    // Un lien cassé (ou inaccessible) échoue ici : on refuse plutôt que de deviner sa cible.
    let mut real = existing.canonicalize().map_err(|e| format!("Accès refusé : {rel} ({e})"))?;
    for t in tail.iter().rev() {
        real.push(t);
    }
    if !real.starts_with(&root) {
        return Err(denied());
    }
    Ok(real)
}

fn rel_display(root: &Path, p: &Path) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    p.strip_prefix(&root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

pub fn list_files(root: &Path, path: &str, depth: usize) -> R<String> {
    let dir = resolve(root, path)?;
    if !dir.is_dir() {
        return Err(format!("{path} n'est pas un dossier"));
    }
    let mut entries: Vec<String> = WalkBuilder::new(&dir)
        .max_depth(Some(depth.clamp(1, 6)))
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
        .flatten()
        .filter(|e| e.depth() > 0)
        .map(|e| {
            let mut s = rel_display(root, e.path());
            if e.file_type().is_some_and(|t| t.is_dir()) {
                s.push('/');
            }
            s
        })
        .collect();
    entries.sort();
    let total = entries.len();
    entries.truncate(MAX_LIST_ENTRIES);
    let mut out = entries.join("\n");
    if total > MAX_LIST_ENTRIES {
        out.push_str(&format!("\n[… {} entrées supplémentaires non affichées]", total - MAX_LIST_ENTRIES));
    }
    if out.is_empty() {
        out = "(dossier vide)".into();
    }
    Ok(out)
}

/// Contenu d'un fichier ordinaire, borné à `MAX_READ_BYTES` (None s'il n'existe pas).
/// Les fichiers spéciaux sont refusés : un tube nommé bloquerait indéfiniment, `/dev/zero`
/// (accès système) remplirait la mémoire. La lecture elle-même reste bornée si le fichier grossit.
fn read_bounded(p: &Path, path: &str) -> R<Option<Vec<u8>>> {
    use std::io::Read;
    let meta = match fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{path} : {e}")),
    };
    if meta.is_dir() {
        return Err(format!("{path} est un dossier, utilisez list_files"));
    }
    if !meta.is_file() {
        return Err(format!("{path} n'est pas un fichier ordinaire"));
    }
    let too_big = |n: u64| format!("{path} est trop volumineux ({} Mo)", n / 1_048_576);
    if meta.len() > MAX_READ_BYTES {
        return Err(too_big(meta.len()));
    }
    let mut bytes = Vec::new();
    fs::File::open(p).and_then(|f| f.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes)).map_err(|e| format!("{path} : {e}"))?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(too_big(bytes.len() as u64));
    }
    Ok(Some(bytes))
}

/// Texte actuel d'un fichier à modifier (erreur s'il est absent ou n'est pas en UTF-8).
fn read_text(p: &Path, path: &str) -> R<String> {
    let bytes = read_bounded(p, path)?.ok_or_else(|| format!("{path} : fichier introuvable"))?;
    String::from_utf8(bytes).map_err(|_| format!("{path} n'est pas un fichier texte UTF-8"))
}

pub fn read_file(root: &Path, path: &str, offset: Option<usize>, limit: Option<usize>) -> R<String> {
    let p = resolve(root, path)?;
    let bytes = read_bounded(&p, path)?.ok_or_else(|| format!("{path} : fichier introuvable"))?;
    number_lines(path, &bytes, offset, limit)
}

/// Contenu numéroté (numéro<TAB>ligne), avec pagination ; partagé avec les dossiers distants.
pub fn number_lines(path: &str, bytes: &[u8], offset: Option<usize>, limit: Option<usize>) -> R<String> {
    if bytes.iter().take(8000).any(|&b| b == 0) {
        return Err(format!("{path} est un fichier binaire"));
    }
    let text = String::from_utf8_lossy(bytes);
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LINES).clamp(1, DEFAULT_READ_LINES);
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
        let line: String = line.chars().take(MAX_LINE_CHARS).collect();
        out.push_str(&format!("{:>6}\t{}\n", i + 1, line));
    }
    if total == 0 {
        return Ok("(fichier vide)".into());
    }
    let end = (start - 1 + limit).min(total);
    if start > 1 || end < total {
        out.push_str(&format!("\n[lignes {start}-{end} sur {total}]"));
    }
    Ok(out)
}

pub fn search(root: &Path, pattern: &str, path: &str, glob: Option<&str>) -> R<String> {
    let re = Regex::new(pattern).map_err(|e| format!("Expression régulière invalide : {e}"))?;
    let base = resolve(root, path)?;
    let mut walker = WalkBuilder::new(&base);
    walker.hidden(false).filter_entry(|e| e.file_name() != ".git");
    if let Some(g) = glob.filter(|g| !g.trim().is_empty()) {
        let mut ob = ignore::overrides::OverrideBuilder::new(&base);
        ob.add(g).map_err(|e| e.to_string())?;
        walker.overrides(ob.build().map_err(|e| e.to_string())?);
    }
    let mut out = String::new();
    let mut count = 0;
    'files: for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if entry.metadata().map(|m| m.len() > MAX_READ_BYTES).unwrap_or(true) {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else { continue };
        if bytes.iter().take(8000).any(|&b| b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let line: String = line.trim().chars().take(300).collect();
                out.push_str(&format!("{}:{}: {}\n", rel_display(root, entry.path()), i + 1, line));
                count += 1;
                if count >= MAX_SEARCH_MATCHES {
                    out.push_str(&format!("[limite de {MAX_SEARCH_MATCHES} résultats atteinte]\n"));
                    break 'files;
                }
            }
        }
    }
    Ok(if out.is_empty() { "Aucune correspondance".into() } else { out })
}

pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut s = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", path.trim_start_matches('/')), &format!("b/{}", path.trim_start_matches('/')))
        .to_string();
    if s.len() > 60_000 {
        let mut cut = 60_000;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("\n[… diff tronqué]");
    }
    s
}

/// Contenu après remplacement, ou erreur si `old` est absent / ambigu.
pub fn apply_edit(current: &str, old: &str, new: &str, replace_all: bool) -> R<String> {
    if old.is_empty() {
        return Err("old_string ne peut pas être vide (utilisez write_file pour créer un fichier)".into());
    }
    // Tolère les fichiers en CRLF quand le modèle envoie des \n.
    let (old, new) = if !current.contains(old) && current.contains("\r\n") && !old.contains('\r') {
        (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
    } else {
        (old.to_owned(), new.to_owned())
    };
    match current.matches(old.as_str()).count() {
        0 => Err("old_string introuvable dans le fichier (vérifiez espaces et indentation, relisez le fichier)".into()),
        1 => Ok(current.replacen(old.as_str(), &new, 1)),
        _ if replace_all => Ok(current.replace(old.as_str(), &new)),
        n => Err(format!("old_string apparaît {n} fois : ajoutez du contexte pour la rendre unique, ou replace_all=true")),
    }
}

/// Calcule le diff d'une modification sans rien écrire (pour l'approbation).
pub fn preview_write(root: &Path, path: &str, content: &str) -> R<String> {
    let p = resolve(root, path)?;
    let old = read_bounded(&p, path)?.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    Ok(unified_diff(path, &old, content))
}

pub fn preview_edit(root: &Path, path: &str, old: &str, new: &str, replace_all: bool) -> R<String> {
    let p = resolve(root, path)?;
    let current = read_text(&p, path)?;
    let updated = apply_edit(&current, old, new, replace_all)?;
    Ok(unified_diff(path, &current, &updated))
}

pub fn write_file(root: &Path, path: &str, content: &str) -> R<(String, String)> {
    let p = resolve(root, path)?;
    let old = read_bounded(&p, path)?.map(|b| String::from_utf8_lossy(&b).into_owned());
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&p, content).map_err(|e| format!("{path} : {e}"))?;
    let diff = unified_diff(path, old.as_deref().unwrap_or(""), content);
    let msg = match old {
        Some(_) => format!("Fichier {path} réécrit ({} lignes).", content.lines().count()),
        None => format!("Fichier {path} créé ({} lignes).", content.lines().count()),
    };
    Ok((msg, diff))
}

pub fn edit_file(root: &Path, path: &str, old: &str, new: &str, replace_all: bool) -> R<(String, String)> {
    let p = resolve(root, path)?;
    let current = read_text(&p, path)?;
    let updated = apply_edit(&current, old, new, replace_all)?;
    fs::write(&p, &updated).map_err(|e| e.to_string())?;
    Ok((format!("Fichier {path} modifié."), unified_diff(path, &current, &updated)))
}

pub fn truncate_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    let head: String = s.chars().take(max / 2).collect();
    let tail: String = s.chars().skip(n - max / 2).collect();
    format!("{head}\n\n[… {} caractères omis …]\n\n{tail}", n - max)
}

/// Exécute une commande shell dans le dossier du projet, avec délai max et annulation.
pub async fn run_command(root: &Path, shell: &Shell, command: &str, timeout_secs: u64, cancel: Arc<Notify>) -> R<String> {
    let root = simplify_path(&root.canonicalize().map_err(|e| e.to_string())?);
    let mut cmd = tokio::process::Command::new(&shell.program);
    cmd.args(crate::shell::args(shell, command));
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if shell.kind == crate::shell::ShellKind::GitBash {
            // Reste dans le dossier courant et évite les messages de profil.
            cmd.env("CHERE_INVOKING", "1").env("MSYS2_PATH_TYPE", "inherit");
        }
    }
    #[cfg(not(windows))]
    cmd.process_group(0); // pour tuer aussi les sous-processus
    cmd.current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("Lancement impossible : {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let read_out = read_capped(stdout);
    let read_err = read_capped(stderr);
    let run = async {
        let (o, e, status) = tokio::join!(read_out, read_err, child.wait());
        (o, e, status)
    };

    let kill_group = || {
        #[cfg(unix)]
        if let Some(pid) = pid {
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
        // Windows : taskkill /T arrête aussi les processus lancés par la commande.
        #[cfg(windows)]
        if let Some(pid) = pid {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .creation_flags(0x0800_0000)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    };

    let (o, e, status) = tokio::select! {
        r = run => r,
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs.clamp(1, 3600))) => {
            kill_group();
            return Err(format!("Délai dépassé ({timeout_secs} s) : commande interrompue"));
        }
        _ = cancel.notified() => {
            kill_group();
            return Err("Commande annulée par l'utilisateur".into());
        }
    };
    let status = status.map_err(|e| e.to_string())?;
    let (o, o_cut) = o;
    let (e, e_cut) = e;
    let mut out = format_output(status.code(), &o, &String::from_utf8_lossy(&e));
    if o_cut || e_cut {
        out.push_str(&format!("\n[… sortie tronquée : au-delà de {} Mo par flux, le reste a été ignoré]", MAX_CAPTURE_BYTES / 1_048_576));
    }
    Ok(out)
}

/// Lit un flux jusqu'au bout en ne conservant que ses `MAX_CAPTURE_BYTES` premiers octets
/// (vrai en second si la suite a été ignorée). Le reste est lu puis jeté : la mémoire reste
/// bornée (`yes` jusqu'au délai max…) sans que le processus ne bloque sur un tube plein.
async fn read_capped<Rd: AsyncRead + Unpin>(mut reader: Rd) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = MAX_CAPTURE_BYTES.saturating_sub(kept.len());
                if n > room {
                    truncated = true;
                }
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    (kept, truncated)
}

/// Résultat d'une commande pour le modèle : code de sortie puis sorties fusionnées (tronquées).
pub fn format_output(code: Option<i32>, stdout: &[u8], stderr: &str) -> String {
    let mut out = String::from_utf8_lossy(stdout).into_owned();
    if !stderr.trim().is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(stderr);
    }
    let out = truncate_middle(out.trim_end(), MAX_OUTPUT_CHARS);
    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
    format!("Code de sortie : {code}\n{}", if out.is_empty() { "(aucune sortie)".into() } else { out })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("md-ws-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/main.rs"), "fn main() {\n    println!(\"a\");\n}\n").unwrap();
        d
    }

    #[test]
    fn verbatim_prefix_is_removed() {
        assert_eq!(simplify_path(Path::new(r"\\?\C:\Users\a")), PathBuf::from(r"C:\Users\a"));
        assert_eq!(simplify_path(Path::new(r"\\?\UNC\srv\share")), PathBuf::from(r"\\srv\share"));
        assert_eq!(simplify_path(Path::new("/home/a")), PathBuf::from("/home/a"));
        assert_eq!(normalize_workspace("ssh:h1:/srv/app"), "ssh:h1:/srv/app");
        assert_eq!(normalize_workspace("/home/a"), "/home/a");
    }

    #[test]
    fn paths_stay_inside_root() {
        let d = tmp();
        assert!(resolve(&d, "src/main.rs").is_ok());
        assert!(resolve(&d, "nouveau/fichier.txt").is_ok());
        assert!(resolve(&d, "../evil").is_err());
        assert!(resolve(&d, "src/../../evil").is_err());
        #[cfg(unix)]
        assert!(resolve(&d, "/etc/passwd").is_err());
        #[cfg(windows)]
        assert!(resolve(&d, r"C:\Windows\win.ini").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", d.join("lien")).unwrap();
            assert!(resolve(&d, "lien/passwd").is_err());
        }
    }

    /// Un lien symbolique cassé ne doit pas être pris pour un fichier à créer :
    /// `fs::write` suivrait le lien vers sa cible hors du projet.
    #[cfg(unix)]
    #[test]
    fn dangling_symlinks_are_refused() {
        let d = tmp();
        let dehors = std::env::temp_dir().join(format!("md-ws-dehors-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dehors).unwrap();
        let cible = dehors.join("authorized_keys");
        std::os::unix::fs::symlink(&cible, d.join("notes.md")).unwrap();
        assert!(resolve(&d, "notes.md").is_err());
        assert!(write_file(&d, "notes.md", "pwned").is_err());
        assert!(!cible.exists());
        // Lien cassé utilisé comme dossier intermédiaire.
        std::os::unix::fs::symlink(dehors.join("absent"), d.join("dossier")).unwrap();
        assert!(resolve(&d, "dossier/x.txt").is_err());
        assert!(write_file(&d, "dossier/x.txt", "pwned").is_err());
        assert!(!dehors.join("absent").exists());
        // Les liens internes valides et les nouveaux fichiers restent autorisés.
        std::os::unix::fs::symlink(d.join("src"), d.join("alias")).unwrap();
        assert!(resolve(&d, "alias/main.rs").is_ok());
        assert!(write_file(&d, "a/b/nouveau.txt", "ok").is_ok());
        assert_eq!(fs::read_to_string(d.join("a/b/nouveau.txt")).unwrap(), "ok");
    }

    /// Chemins réseau / périphériques Windows refusés sans accès disque (fuite NTLM).
    #[cfg(windows)]
    #[test]
    fn unc_paths_are_refused_lexically() {
        let d = tmp();
        for p in [
            r"\\attacker\share\x",
            r"//attacker/share/x",
            r"\\?\UNC\attacker\share\x",
            r"\\.\pipe\x",
            r"\\.\UNC\attacker\share\x",
            r"\\?\GLOBALROOT\Device\Mup\attacker\share\x",
        ] {
            assert!(resolve(&d, p).is_err(), "{p}");
        }
        // Contrôle lexical seul (aucun accès réseau) : même partage que le projet → accepté.
        let unc_root = Path::new(r"\\?\UNC\srv\Share\projet");
        assert!(!foreign_prefix(unc_root, Path::new(r"\\SRV\share\projet\x")));
        assert!(!foreign_prefix(unc_root, Path::new(r"\\?\UNC\srv\share\projet\x")));
        assert!(foreign_prefix(unc_root, Path::new(r"\\autre\share\projet\x")));
        assert!(foreign_prefix(unc_root, Path::new(r"\\.\pipe\x")));
        let disk_root = Path::new(r"\\?\C:\projet");
        assert!(!foreign_prefix(disk_root, Path::new(r"C:\Windows\win.ini")));
        assert!(!foreign_prefix(disk_root, Path::new(r"\\?\C:\projet\x")));
        assert!(!foreign_prefix(disk_root, Path::new("src/main.rs")));
        assert!(foreign_prefix(disk_root, Path::new(r"\\srv\share\x")));
        // Les chemins locaux du projet fonctionnent toujours.
        assert!(resolve(&d, "src/main.rs").is_ok());
        assert!(resolve(&d, r"src\main.rs").is_ok());
    }

    /// Variantes de remontée `..` et chemins absolus : tout ce qui sort de la racine est refusé.
    #[test]
    fn traversal_variants_are_refused() {
        let d = tmp();
        let root = d.canonicalize().unwrap();
        for p in ["..", "../", "./../x", "a/../../x", "src/./../../x", "src/../src/../../x", "a/b/../../../x", "src/main.rs/../../../x"] {
            assert!(resolve(&d, p).is_err(), "{p}");
            assert!(write_file(&d, p, "x").is_err(), "{p}");
        }
        #[cfg(unix)]
        for p in ["/etc/passwd", "//etc/passwd", "/../etc/passwd", "/tmp", "/"] {
            assert!(resolve(&d, p).is_err(), "{p}");
        }
        #[cfg(windows)]
        for p in [r"src\..\..\x", r"src/..\..\x", r"C:\Windows\win.ini", r"\Windows\win.ini", r"\\?\C:\Windows\win.ini", r"C:..\x"] {
            assert!(resolve(&d, p).is_err(), "{p}");
        }
        // Remontées qui restent dans la racine, et chemin absolu interne : acceptés.
        assert_eq!(resolve(&d, "a/../src/main.rs").unwrap(), root.join("src").join("main.rs"));
        assert_eq!(resolve(&d, root.join("src").join("main.rs").to_str().unwrap()).unwrap(), root.join("src").join("main.rs"));
        assert_eq!(resolve(&d, "  src/main.rs  ").unwrap(), root.join("src").join("main.rs"));
        // Unix : `\` n'est pas un séparateur, c'est un nom de fichier (interne) comme un autre.
        #[cfg(unix)]
        assert!(resolve(&d, r"src\..\..\x").unwrap().starts_with(&root));
    }

    /// Liens symboliques qui sortent de la racine : dossier, fichier, élément intermédiaire,
    /// chaîne de liens, lien relatif, lien créé après un premier contrôle.
    #[cfg(unix)]
    #[test]
    fn symlink_escapes_are_refused() {
        use std::os::unix::fs::symlink;
        let d = tmp();
        let dehors = std::env::temp_dir().join(format!("md-ws-dehors-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dehors).unwrap();
        fs::write(dehors.join("secret.txt"), "SECRET\n").unwrap();
        symlink(&dehors, d.join("lien_dossier")).unwrap();
        symlink(dehors.join("secret.txt"), d.join("lien_fichier")).unwrap();
        symlink("..", d.join("lien_parent")).unwrap();
        symlink("c2", d.join("c1")).unwrap();
        symlink(&dehors, d.join("c2")).unwrap();
        let nom = dehors.file_name().unwrap().to_str().unwrap();
        symlink(format!("../../{nom}"), d.join("src").join("lien_relatif")).unwrap();
        for p in ["lien_dossier/secret.txt", "lien_dossier", "lien_fichier", "lien_parent/x", "c1/secret.txt", "src/lien_relatif/secret.txt"] {
            assert!(resolve(&d, p).is_err(), "{p}");
            assert!(read_file(&d, p, None, None).is_err(), "{p}");
        }
        // Écriture à travers un lien : ni le fichier extérieur, ni un nouveau sous-dossier dehors.
        assert!(write_file(&d, "lien_fichier", "pwned").is_err());
        assert!(edit_file(&d, "lien_fichier", "SECRET", "pwned", false).is_err());
        assert!(write_file(&d, "lien_dossier/nouveau/x.txt", "pwned").is_err());
        assert!(write_file(&d, "c1/y.txt", "pwned").is_err());
        assert_eq!(fs::read_to_string(dehors.join("secret.txt")).unwrap(), "SECRET\n");
        assert!(!dehors.join("nouveau").exists() && !dehors.join("y.txt").exists());
        // Les outils de parcours ne suivent pas les liens vers l'extérieur.
        assert!(!list_files(&d, ".", 6).unwrap().contains("secret.txt"));
        assert_eq!(search(&d, "SECRET", ".", None).unwrap(), "Aucune correspondance");
        // Lien créé après un premier contrôle : write_file résout de nouveau le chemin.
        assert!(resolve(&d, "tard/x.txt").is_ok());
        symlink(&dehors, d.join("tard")).unwrap();
        assert!(write_file(&d, "tard/x.txt", "pwned").is_err());
        assert!(!dehors.join("x.txt").exists());
        let _ = fs::remove_dir_all(&dehors);
    }

    /// Hors Windows, les formes UNC / périphérique / flux NTFS ne sont que des noms de fichiers :
    /// soit ils restent dans la racine, soit (`//hôte/…`, absolu) ils sont refusés.
    #[cfg(unix)]
    #[test]
    fn windows_forms_are_inert_on_unix() {
        let d = tmp();
        let root = d.canonicalize().unwrap();
        for p in [r"\\attacker\share\x", r"\\?\UNC\attacker\share\x", r"\\.\pipe\x", r"\\?\C:\Windows\win.ini", "C:/Windows/win.ini", "notes.txt:flux", ".git::$INDEX_ALLOCATION"] {
            assert!(!foreign_prefix(&root, Path::new(p)), "{p}");
            assert!(resolve(&d, p).unwrap().starts_with(&root), "{p}");
        }
        assert!(resolve(&d, "//attacker/share/x").is_err());
    }

    /// Plafonds de sortie : lignes et nombre de lignes de read_file, entrées de list_files,
    /// résultats de search (et fichiers > 5 Mo ignorés par la recherche).
    #[test]
    fn outputs_are_capped() {
        let d = tmp();
        let ligne = "x".repeat(MAX_LINE_CHARS + 10);
        fs::write(d.join("long.txt"), format!("{ligne}\n").repeat(DEFAULT_READ_LINES + 500)).unwrap();
        let out = read_file(&d, "long.txt", None, Some(1_000_000)).unwrap();
        assert_eq!(out.lines().filter(|l| l.contains('\t')).count(), DEFAULT_READ_LINES);
        assert!(out.lines().all(|l| l.chars().count() <= MAX_LINE_CHARS + 8), "ligne non tronquée");
        assert!(out.contains(&format!("[lignes 1-{DEFAULT_READ_LINES} sur {}]", DEFAULT_READ_LINES + 500)));
        fs::create_dir_all(d.join("beaucoup")).unwrap();
        for i in 0..MAX_LIST_ENTRIES + 100 {
            fs::write(d.join("beaucoup").join(format!("f{i}.txt")), "aiguille\n").unwrap();
        }
        let list = list_files(&d, "beaucoup", 1).unwrap();
        assert_eq!(list.lines().count(), MAX_LIST_ENTRIES + 1);
        assert!(list.contains("[… 100 entrées supplémentaires non affichées]"));
        let found = search(&d, "aiguille", ".", None).unwrap();
        assert_eq!(found.lines().count(), MAX_SEARCH_MATCHES + 1);
        assert!(found.contains("limite de 200 résultats"));
        let gros = d.join("gros").join("data.txt");
        fs::create_dir_all(gros.parent().unwrap()).unwrap();
        fs::write(&gros, "foin_unique\n").unwrap();
        fs::OpenOptions::new().write(true).open(&gros).unwrap().set_len(MAX_READ_BYTES + 1).unwrap();
        assert_eq!(search(&d, "foin_unique", "gros", None).unwrap(), "Aucune correspondance");
    }

    /// Lance `f` dans un fil séparé : échoue (au lieu de bloquer le test) s'il ne rend pas la main.
    #[cfg(unix)]
    fn within_5s<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(f()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("{what} : bloqué"))
    }

    /// Fichiers spéciaux et fichiers énormes : ni blocage (tube nommé) ni lecture sans fin
    /// (`/dev/zero` via l'accès système), y compris pour le diff calculé avant approbation.
    #[cfg(unix)]
    #[test]
    fn special_and_huge_files_are_not_read() {
        let d = tmp();
        let fifo = d.join("tube");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let r = d.clone();
        let res = within_5s("read_file(tube)", move || {
            (read_file(&r, "tube", None, None), preview_write(&r, "tube", "x"), write_file(&r, "tube", "x"), preview_edit(&r, "tube", "a", "b", false))
        });
        assert!(res.0.is_err() && res.1.is_err() && res.2.is_err() && res.3.is_err(), "{res:?}");
        // Accès système (racine « / ») : /dev/zero ne doit pas être lu jusqu'à épuisement de la mémoire.
        let res = within_5s("/dev/zero", || (read_file(Path::new("/"), "/dev/zero", None, None), preview_write(Path::new("/"), "/dev/zero", "x")));
        assert!(res.0.is_err() && res.1.is_err(), "{res:?}");
        // Fichier ordinaire au-delà de la limite : refusé avant lecture, aussi pour le diff d'approbation.
        let gros = fs::File::create(d.join("gros.log")).unwrap();
        gros.set_len(MAX_READ_BYTES + 1).unwrap();
        assert!(read_file(&d, "gros.log", None, None).unwrap_err().contains("trop volumineux"));
        assert!(preview_write(&d, "gros.log", "x").unwrap_err().contains("trop volumineux"));
        assert!(preview_edit(&d, "gros.log", "a", "b", false).unwrap_err().contains("trop volumineux"));
        assert!(edit_file(&d, "gros.log", "a", "b", false).unwrap_err().contains("trop volumineux"));
        // Les cas ordinaires restent inchangés.
        assert!(preview_write(&d, "neuf.txt", "x").unwrap().contains("+x"));
        assert!(read_file(&d, "absent.txt", None, None).is_err());
        assert!(edit_file(&d, "absent.txt", "a", "b", false).is_err());
    }

    #[tokio::test]
    async fn captured_output_is_capped() {
        let data = vec![b'a'; MAX_CAPTURE_BYTES + 100_000];
        let (kept, cut) = read_capped(&data[..]).await;
        assert_eq!(kept.len(), MAX_CAPTURE_BYTES);
        assert!(cut);
        let (kept, cut) = read_capped(&b"court"[..]).await;
        assert_eq!(kept, b"court");
        assert!(!cut);
    }

    #[test]
    fn edit_requires_unique_match() {
        let d = tmp();
        let (_, diff) = edit_file(&d, "src/main.rs", "\"a\"", "\"b\"", false).unwrap();
        assert!(diff.contains("+    println!(\"b\");"));
        fs::write(d.join("x.txt"), "a a").unwrap();
        assert!(edit_file(&d, "x.txt", "a", "b", false).is_err());
        assert!(edit_file(&d, "x.txt", "a", "b", true).is_ok());
        assert_eq!(fs::read_to_string(d.join("x.txt")).unwrap(), "b b");
    }

    #[test]
    fn edit_tolerates_crlf() {
        let d = tmp();
        fs::write(d.join("w.txt"), "un\r\ndeux\r\n").unwrap();
        edit_file(&d, "w.txt", "un\ndeux", "1\n2", false).unwrap();
        assert_eq!(fs::read_to_string(d.join("w.txt")).unwrap(), "1\r\n2\r\n");
    }

    #[test]
    fn read_and_search() {
        let d = tmp();
        assert!(read_file(&d, "src/main.rs", None, None).unwrap().contains("     2\t    println!"));
        assert!(search(&d, "println", ".", Some("*.rs")).unwrap().contains("src/main.rs:2:"));
        assert!(list_files(&d, ".", 2).unwrap().contains("src/main.rs"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commands_run_in_root_and_time_out() {
        let d = tmp();
        let sh = crate::shell::detect("auto");
        let out = run_command(&d, &sh, "pwd && echo err >&2", 10, Arc::new(Notify::new())).await.unwrap();
        assert!(out.contains("Code de sortie : 0"));
        assert!(out.contains("err"));
        let err = run_command(&d, &sh, "sleep 5", 1, Arc::new(Notify::new())).await.unwrap_err();
        assert!(err.contains("Délai"));
        let big = run_command(&d, &sh, "yes | head -c 3000000", 30, Arc::new(Notify::new())).await.unwrap();
        assert!(big.contains("Code de sortie : 0") && big.contains("sortie tronquée"), "{big}");
    }

    /// Exécuté par la CI Windows : chaque shell disponible doit lancer une commande
    /// et remonter fidèlement le code de sortie.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_shells_run_commands() {
        use crate::shell::{detect, ShellKind};
        let d = tmp();
        for pref in ["auto", "pwsh", "powershell"] {
            let sh = detect(pref);
            let ok = run_command(&d, &sh, "echo bonjour", 60, Arc::new(Notify::new())).await.unwrap();
            assert!(ok.contains("Code de sortie : 0") && ok.contains("bonjour"), "{pref} ({:?}) : {ok}", sh.kind);
            let fail = if sh.kind == ShellKind::GitBash { "exit 3" } else { "cmd /c exit 3" };
            let ko = run_command(&d, &sh, fail, 60, Arc::new(Notify::new())).await.unwrap();
            assert!(ko.contains("Code de sortie : 3"), "{pref} ({:?}) : {ko}", sh.kind);
        }
        // Accents et écriture dans le dossier du projet.
        let sh = detect("auto");
        let cmd = if sh.kind == ShellKind::GitBash { "echo 'é' > accent.txt && cat accent.txt" } else { "Set-Content accent.txt 'é'; Get-Content accent.txt" };
        let out = run_command(&d, &sh, cmd, 60, Arc::new(Notify::new())).await.unwrap();
        assert!(out.contains('é'), "{:?} : {out}", sh.kind);
        assert!(d.join("accent.txt").is_file());
    }
}
