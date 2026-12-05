//! Connexions SSH via le client OpenSSH du système : ~/.ssh/config, alias,
//! ProxyJump, agent et clés fonctionnent comme dans un terminal.
//!
//! - Authentification par clé : `BatchMode=yes`, jamais d'invite ; l'agent SSH ou une clé
//!   sans phrase secrète sont utilisés.
//! - Authentification par mot de passe : les invites (mot de passe, code 2FA) passent par
//!   l'application (voir `askpass`) ; une seule authentification par hôte grâce à ControlMaster.
//! - Hôtes inconnus : l'empreinte est montrée à l'utilisateur avant toute confiance.
//! - Sous macOS/Linux, les connexions sont réutilisées (ControlMaster).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

type R<T> = Result<T, String>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SshHost {
    #[serde(default)]
    pub id: String,
    /// Nom affiché.
    pub label: String,
    /// Alias de ~/.ssh/config, nom d'hôte ou adresse IP.
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: Option<String>,
    /// Clé privée à utiliser (sinon : agent SSH et configuration habituelle).
    #[serde(default)]
    pub identity_file: Option<String>,
    /// Dernier système détecté (`uname -srm`), pour informer le modèle.
    #[serde(default)]
    pub system: Option<String>,
    /// `"password"` : mot de passe et codes 2FA demandés via l'application ; sinon clé ou agent.
    #[serde(default)]
    pub auth: Option<String>,
    /// Un mot de passe est enregistré dans le trousseau (information pour l'interface).
    #[serde(default)]
    pub has_password: bool,
    /// Mot de passe saisi pour un test de connexion : en mémoire seulement.
    #[serde(skip)]
    pub secret: Option<String>,
}

impl SshHost {
    pub fn uses_password(&self) -> bool {
        self.auth.as_deref() == Some("password")
    }
}

pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Taille maximale conservée pour chacun des flux (stdout, stderr) d'une commande : au-delà,
/// la sortie est lue jusqu'au bout (le programme n'est pas bloqué) mais ignorée. Évite qu'un
/// `git diff` énorme ou une commande qui s'emballe épuise la mémoire de l'application.
/// Supérieure à `workspace::MAX_READ_BYTES` : la lecture d'un fichier distant n'est jamais tronquée.
pub const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Lit `r` jusqu'à la fin en ne gardant que `MAX_STREAM_BYTES` octets dans `buf`.
/// Renvoie `true` si la sortie a été tronquée.
pub async fn read_capped<Rd: AsyncRead + Unpin>(mut r: Rd, buf: &mut Vec<u8>) -> bool {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut cut = false;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = MAX_STREAM_BYTES.saturating_sub(buf.len());
                cut |= n > room;
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    cut
}

/// Signale dans `stderr` les flux tronqués par `read_capped`.
pub fn note_truncation(stderr: &mut String, stdout_cut: bool, stderr_cut: bool) {
    for (cut, what) in [(stdout_cut, "sortie standard"), (stderr_cut, "sortie d'erreur")] {
        if cut {
            if !stderr.is_empty() && !stderr.ends_with('\n') {
                stderr.push('\n');
            }
            stderr.push_str(&format!("[… {what} tronquée au-delà de {} Mo]", MAX_STREAM_BYTES / (1024 * 1024)));
        }
    }
}

/// Citation shell POSIX : 'it'\''s'.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Commande donnée à ssh pour exécuter `script` avec `sh`. sshd la fait interpréter par le
/// shell de connexion de l'utilisateur, qui n'est pas toujours POSIX : entre apostrophes, fish
/// interprète `\'` et `\\` (un nom de fichier contenant `\'` sortait de la citation et exécutait
/// une commande, sans passer par `md_guard`), csh et tcsh refusent les retours à la ligne et
/// exécutaient le script ligne à ligne. Le script voyage donc en base64 : la commande ne
/// contient que des caractères neutres pour tous ces shells.
fn remote_command(script: &str) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(script);
    format!(
        "exec sh -c 'b={b64}; for d in \"base64 -d\" \"base64 -D\" \"openssl base64 -d -A\"; do s=$(printf %s \"$b\" | $d 2>/dev/null) && break; done || exit 126; eval \"$s\"'"
    )
}

fn exe(name: &str) -> PathBuf {
    if cfg!(windows) {
        // Client OpenSSH intégré à Windows 10/11.
        if let Some(root) = std::env::var_os("SystemRoot") {
            let p = PathBuf::from(root).join("System32").join("OpenSSH").join(format!("{name}.exe"));
            if p.is_file() {
                return p;
            }
        }
        PathBuf::from(format!("{name}.exe"))
    } else {
        PathBuf::from(name)
    }
}

fn valid_token(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn validate(h: &SshHost) -> R<()> {
    if !valid_token(&h.host) {
        return Err("Hôte invalide (ni espace, ni tiret initial)".into());
    }
    if let Some(u) = h.user.as_deref().filter(|u| !u.is_empty()) {
        if !valid_token(u) {
            return Err("Nom d'utilisateur invalide".into());
        }
    }
    if let Some(k) = h.identity_file.as_deref().filter(|k| !k.is_empty()) {
        if !expand_home(k).is_file() {
            return Err(format!("Clé privée introuvable : {k}"));
        }
    }
    Ok(())
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")), home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ => PathBuf::from(p),
    }
}

/// Dossier court pour les sockets ControlMaster (limite de ~104 caractères sous macOS) et celle
/// du relais askpass : fermé aux autres comptes.
#[cfg(unix)]
pub(crate) fn control_dir() -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    private_dir(PathBuf::from(format!("/tmp/md-ssh-{uid}")), uid)
}

/// `dir` (créé au besoin), s'il s'agit d'un vrai dossier à nous, fermé aux autres.
#[cfg(unix)]
fn private_dir(dir: PathBuf, uid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if std::fs::symlink_metadata(&dir).is_err() {
        std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    }
    // On refuse un dossier qui ne nous appartient pas ou ouvert à d'autres, et un lien
    // symbolique : posé dans /tmp par un autre compte vers l'un de nos dossiers, il passerait le
    // contrôle puis serait redirigé vers un dossier à lui (sockets ControlMaster détournées).
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.file_type().is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0).then_some(dir)
}

fn common_args(h: &SshHost) -> Vec<String> {
    let batch = if h.uses_password() { "BatchMode=no" } else { "BatchMode=yes" };
    let mut a: Vec<String> = [
        "-o", batch,
        "-o", "ConnectTimeout=15",
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=3",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(p) = h.port {
        a.extend(["-p".into(), p.to_string()]);
    }
    if let Some(u) = h.user.as_deref().filter(|u| !u.is_empty()) {
        a.extend(["-l".into(), u.into()]);
    }
    if let Some(k) = h.identity_file.as_deref().filter(|k| !k.is_empty()) {
        a.extend(["-i".into(), expand_home(k).display().to_string(), "-o".into(), "IdentitiesOnly=yes".into()]);
    }
    a
}

fn base_command(h: &SshHost, extra: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(exe("ssh"));
    cmd.arg("-T").args(common_args(h)).args(extra);
    #[cfg(unix)]
    if let Some(dir) = control_dir() {
        cmd.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}/%C", dir.display()),
            "-o",
            "ControlPersist=600",
        ]);
    }
    if h.uses_password() {
        cmd.envs(crate::askpass::env_for(h));
        // Les invites passent par l'application : jamais de confirmation d'hôte par ce biais
        // (l'empreinte est montrée dans l'interface). Placé après `extra`, qui a la priorité.
        cmd.args(["-o", "StrictHostKeyChecking=yes"]);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd.kill_on_drop(true);
    cmd
}

/// Verrous par hôte : une seule authentification à la fois (une seule invite 2FA).
#[cfg(unix)]
static AUTH_LOCKS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);

/// Hôte à mot de passe : établit la connexion maîtresse avant les commandes, pour ne
/// s'authentifier qu'une fois (les commandes suivantes la réutilisent pendant 10 min).
/// Renvoie false si la réutilisation n'est pas possible (Windows).
async fn ensure_master(h: &SshHost) -> R<bool> {
    #[cfg(unix)]
    {
        if control_dir().is_none() {
            return Ok(false);
        }
        let lock = AUTH_LOCKS.lock().unwrap().entry(host_key(h)).or_default().clone();
        let _guard = lock.lock().await;
        let mut check = base_command(h, &["-O", "check"]);
        check.arg("--").arg(&h.host).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if check.status().await.is_ok_and(|s| s.success()) {
            return Ok(true);
        }
        let mut cmd = base_command(h, &[]);
        cmd.arg("--").arg(&h.host).arg("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        let out = tokio::time::timeout(AUTH_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "Authentification SSH : délai dépassé".to_string())?
            .map_err(|e| format!("Impossible de lancer ssh : {e}"))?;
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            return Err(connection_error(&e, true).unwrap_or_else(|| format!("Échec de la connexion SSH : {}", e.trim())));
        }
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = h;
        Ok(false)
    }
}

/// Temps laissé pour s'authentifier (saisie d'un mot de passe ou d'un code 2FA).
const AUTH_TIMEOUT: Duration = Duration::from_secs(200);

/// Préfixe de l'erreur « OpenSSH trop ancien pour un mot de passe via un rebond » :
/// `OPENSSH_OLD:<version>:<message>`, traduit par l'interface.
pub const OPENSSH_OLD: &str = "OPENSSH_OLD:";

/// Version (majeure, mineure) du client OpenSSH, d'après `ssh -V` : « OpenSSH_9.2p1 … »,
/// « OpenSSH_for_Windows_8.1p1 … ».
fn parse_openssh_version(s: &str) -> Option<(u32, u32)> {
    let rest = &s[s.find("OpenSSH_")? + "OpenSSH_".len()..];
    let rest = rest.strip_prefix("for_Windows_").unwrap_or(rest);
    let (major, rest) = rest.split_once('.')?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Version du client OpenSSH du système (une fois par lancement) ; None si inconnue.
async fn openssh_version() -> Option<(u32, u32)> {
    static VERSION: tokio::sync::OnceCell<Option<(u32, u32)>> = tokio::sync::OnceCell::const_new();
    *VERSION
        .get_or_init(|| async {
            let mut cmd = tokio::process::Command::new(exe("ssh"));
            cmd.arg("-V").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let out = cmd.output().await.ok()?;
            parse_openssh_version(&String::from_utf8_lossy(&out.stderr)).or_else(|| parse_openssh_version(&String::from_utf8_lossy(&out.stdout)))
        })
        .await
}

/// Authentification par mot de passe à travers un rebond (ProxyJump, ProxyCommand) : le ssh du
/// rebond hérite de `SSH_ASKPASS`, ses invites arrivent donc à l'application. Avant OpenSSH 8.4,
/// les invites keyboard-interactive ne sont pas préfixées par « (user@hôte) » : un rebond peut
/// afficher « admin@cible's password: » et recevoir le mot de passe de la cible, et
/// `SSH_ASKPASS_REQUIRE` n'existe pas (une invite peut partir vers le terminal). Refus d'office
/// (version inconnue comprise) ; sans rebond, toutes les invites viennent du serveur attendu.
fn check_askpass_support(version: Option<(u32, u32)>, proxied: bool) -> R<()> {
    if !proxied || version.is_some_and(|v| v >= (8, 4)) {
        return Ok(());
    }
    let v = version.map(|(a, b)| format!("{a}.{b}")).unwrap_or_default();
    Err(format!(
        "{OPENSSH_OLD}{v}:Client OpenSSH {} : l'authentification par mot de passe à travers un rebond (ProxyJump, ProxyCommand) \
         exige OpenSSH 8.4 ou plus récent, sans quoi les invites du rebond ne se distinguent pas de celles du serveur. \
         Mettez à jour OpenSSH ou utilisez une clé.",
        if v.is_empty() { "de version inconnue".to_string() } else { v.clone() }
    ))
}

/// Hôte à mot de passe : refuse les configurations où l'askpass ne peut pas être sûr.
async fn ensure_askpass_safe(h: &SshHost) -> R<()> {
    if !h.uses_password() {
        return Ok(());
    }
    remember_hostname(h).await;
    // Configuration effective inconnue (`ssh -G` en échec) : rebond possible.
    let proxied = resolved(h).is_none_or(|e| e.proxied);
    if !proxied {
        return Ok(());
    }
    check_askpass_support(openssh_version().await, proxied)
}

/// Traduit les erreurs de connexion d'OpenSSH en messages clairs.
fn connection_error(stderr: &str, password: bool) -> Option<String> {
    let s = stderr.to_lowercase();
    let msg = if s.contains("host key verification failed") || s.contains("no matching host key") && s.contains("known_hosts") {
        "HOSTKEY: hôte inconnu ou clé d'hôte modifiée. Vérifiez l'empreinte avant de lui faire confiance."
    } else if s.contains("remote host identification has changed") {
        "ATTENTION : la clé de cet hôte a changé (attaque possible ou serveur réinstallé). Vérifiez puis corrigez ~/.ssh/known_hosts."
    } else if s.contains("permission denied") && password {
        "Authentification refusée : mot de passe ou code incorrect, ou saisie annulée."
    } else if s.contains("permission denied") {
        "Authentification refusée : ajoutez votre clé à l'agent SSH (ssh-add), indiquez une clé sans phrase secrète, ou choisissez l'authentification par mot de passe."
    } else if s.contains("could not resolve hostname") {
        "Nom d'hôte introuvable (DNS ou alias ~/.ssh/config)."
    } else if s.contains("connection refused") {
        "Connexion refusée (service SSH arrêté ou mauvais port)."
    } else if s.contains("timed out") || s.contains("no route to host") || s.contains("network is unreachable") {
        "Serveur injoignable (délai dépassé)."
    } else if s.contains("connection closed") || s.contains("broken pipe") || s.contains("kex_exchange_identification") {
        "La connexion SSH a été fermée par le serveur."
    } else {
        return None;
    };
    Some(msg.into())
}

const PID_MARKER: &str = "__MDPID__";

/// Exécute `script` avec `sh` sur l'hôte distant.
/// Si `cancel` se déclenche (ou au délai), le groupe de processus distant est tué.
pub async fn exec(h: &SshHost, script: &str, stdin: Option<Vec<u8>>, timeout: Duration, cancel: Option<Arc<Notify>>) -> R<Output> {
    validate(h)?;
    // `sh` supprimerait le NUL du script décodé : « .\0. » deviendrait « .. » après le contrôle lexical.
    if script.contains('\0') {
        return Err("Caractère NUL interdit dans une commande ou un chemin distant".into());
    }
    // Mot de passe : configuration effective mémorisée (invites attendues), rebond vérifié.
    ensure_askpass_safe(h).await?;
    // Mot de passe sans connexion réutilisable (Windows) : chaque commande s'authentifie.
    let timeout = if h.uses_password() && !ensure_master(h).await? { timeout + AUTH_TIMEOUT } else { timeout };
    // $$ est le PID du shell qui exécute le script, chef de session côté sshd :
    // il sert à tuer toute la commande en cas d'annulation.
    let remote = remote_command(&format!("echo {PID_MARKER}$$ >&2\n{script}"));
    let mut cmd = base_command(h, &[]);
    cmd.arg("--").arg(&h.host).arg(remote);
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("Impossible de lancer ssh : {e}. Le client OpenSSH est-il installé ?"))?;

    if let Some(data) = stdin {
        let mut si = child.stdin.take().unwrap();
        tokio::spawn(async move {
            let _ = si.write_all(&data).await;
            let _ = si.shutdown().await;
        });
    }
    let out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let err_task = {
        let buf = err_buf.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            let mut cut = false;
            while let Ok(n) = err.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                // Au-delà de la limite, on continue de lire (ssh ne doit pas bloquer) sans garder.
                cut |= {
                    let mut b = buf.lock().unwrap();
                    let room = MAX_STREAM_BYTES.saturating_sub(b.len());
                    b.extend_from_slice(&chunk[..n.min(room)]);
                    n > room
                };
            }
            cut
        })
    };
    let run = async {
        let mut o = Vec::new();
        let out_cut = read_capped(out, &mut o).await;
        let status = child.wait().await;
        let err_cut = err_task.await.unwrap_or(false);
        (o, out_cut, err_cut, status)
    };
    let cancelled = async {
        match &cancel {
            Some(c) => c.notified().await,
            None => std::future::pending().await,
        }
    };

    let remote_pid = || {
        let e = String::from_utf8_lossy(&err_buf.lock().unwrap()).into_owned();
        e.lines().find_map(|l| l.trim().strip_prefix(PID_MARKER).and_then(|p| p.parse::<u32>().ok()))
    };
    // Arrêt du groupe de processus distant : TERM, attente, puis KILL si nécessaire.
    // Exécuté par sh (indépendamment du shell de connexion) et attendu avant de rendre la main.
    let kill_remote = |pid: Option<u32>| {
        let host = h.clone();
        async move {
            let Some(pid) = pid else { return };
            let script = format!(
                "kill -TERM -{pid} 2>/dev/null || exit 0; for i in 1 2 3 4 5; do kill -0 -{pid} 2>/dev/null || exit 0; sleep 1; done; kill -KILL -{pid} 2>/dev/null; true"
            );
            let mut k = base_command(&host, &[]);
            k.arg("--").arg(&host.host).arg(remote_command(&script));
            k.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            if let Ok(mut c) = k.spawn() {
                let _ = tokio::time::timeout(Duration::from_secs(30), c.wait()).await;
            }
        }
    };

    let (stdout, out_cut, err_cut, status) = tokio::select! {
        r = run => r,
        _ = tokio::time::sleep(timeout) => {
            kill_remote(remote_pid()).await;
            return Err(format!("Délai dépassé ({} s) : commande distante interrompue", timeout.as_secs()));
        }
        _ = cancelled => {
            kill_remote(remote_pid()).await;
            return Err("Commande annulée par l'utilisateur".into());
        }
    };
    let status = status.map_err(|e| e.to_string())?;
    let raw_err = String::from_utf8_lossy(&err_buf.lock().unwrap()).into_owned();
    let marker_seen = raw_err.contains(PID_MARKER);
    let mut stderr: String = raw_err
        .lines()
        .filter(|l| !l.trim().starts_with(PID_MARKER))
        .collect::<Vec<_>>()
        .join("\n");
    // Code 255 sans que le script ait démarré : échec de connexion SSH.
    if status.code() == Some(255) && !marker_seen {
        return Err(connection_error(&stderr, h.uses_password()).unwrap_or_else(|| format!("Échec de la connexion SSH : {}", stderr.trim())));
    }
    note_truncation(&mut stderr, out_cut, err_cut);
    Ok(Output { code: status.code(), stdout, stderr })
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    pub ok: bool,
    pub error: Option<String>,
    /// L'hôte n'est pas (encore) dans known_hosts : afficher les empreintes.
    pub needs_trust: bool,
    pub fingerprints: Vec<String>,
    pub system: Option<String>,
    pub user: Option<String>,
    pub home: Option<String>,
    pub git: Option<String>,
}

pub async fn test(h: &SshHost) -> TestResult {
    let script = r#"printf '%s\n' "$(uname -srm 2>/dev/null)" "$(id -un 2>/dev/null)" "$HOME" "$(git --version 2>/dev/null)""#;
    match exec(h, script, None, Duration::from_secs(30), None).await {
        Ok(o) => {
            let text = o.stdout_text();
            let mut l = text.lines().map(|s| s.trim().to_string()).map(|s| (!s.is_empty()).then_some(s));
            TestResult {
                ok: true,
                system: l.next().flatten(),
                user: l.next().flatten(),
                home: l.next().flatten(),
                git: l.next().flatten(),
                ..Default::default()
            }
        }
        Err(e) if e.starts_with("HOSTKEY:") => {
            let fingerprints = scan(h).await.map(|(_, f)| f).unwrap_or_default();
            TestResult {
                error: Some(e.trim_start_matches("HOSTKEY:").trim().to_string()),
                needs_trust: true,
                fingerprints,
                ..Default::default()
            }
        }
        Err(e) => TestResult { error: Some(e), ..Default::default() },
    }
}

/// Configuration effective d'un hôte, d'après `ssh -G` (alias de ~/.ssh/config résolus).
#[derive(Clone)]
struct Effective {
    hostname: String,
    port: u16,
    /// Utilisateur effectif (`-l`, `user@hôte`, `User` de ~/.ssh/config ou compte local).
    user: Option<String>,
    /// `HostKeyAlias` : OpenSSH l'affiche à la place du nom d'hôte dans ses invites.
    host_key_alias: Option<String>,
    /// Connexion par un rebond (`ProxyJump` ou `ProxyCommand`).
    proxied: bool,
}

/// Configurations effectives déjà résolues, par hôte.
static RESOLVED: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Effective>>> = std::sync::LazyLock::new(Default::default);

fn host_key(h: &SshHost) -> String {
    format!("{}|{}|{:?}", h.host, h.user.as_deref().unwrap_or(""), h.port)
}

fn resolved(h: &SshHost) -> Option<Effective> {
    RESOLVED.lock().unwrap().get(&host_key(h)).cloned()
}

/// Noms (en minuscules) sous lesquels OpenSSH désigne cet hôte dans ses invites
/// (« user@hôte's password: »), et utilisateur attendu s'il est connu (en minuscules).
pub fn prompt_identity(h: &SshHost) -> (Vec<String>, Option<String>) {
    identity(h, resolved(h).as_ref())
}

fn identity(h: &SshHost, eff: Option<&Effective>) -> (Vec<String>, Option<String>) {
    let (given_user, given_host) = match h.host.rsplit_once('@') {
        Some((u, host)) => (Some(u.to_string()), host.to_string()),
        None => (None, h.host.clone()),
    };
    let mut hosts = vec![given_host];
    let mut user = h.user.clone().filter(|u| !u.is_empty()).or(given_user);
    if let Some(e) = eff {
        hosts.push(e.hostname.clone());
        hosts.extend(e.host_key_alias.clone());
        // `ssh -G` donne l'utilisateur réellement employé par ssh : il fait foi.
        user = e.user.clone().or(user);
    }
    let mut hosts: Vec<String> = hosts.into_iter().filter(|n| !n.is_empty()).map(|n| n.to_lowercase()).collect();
    hosts.sort();
    hosts.dedup();
    (hosts, user.filter(|u| !u.is_empty()).map(|u| u.to_lowercase()))
}

/// Résout et mémorise la configuration effective : les invites d'OpenSSH mentionnent
/// l'utilisateur et le nom d'hôte (« user@hôte's password: »), ce qui permet de ne répondre
/// qu'au serveur attendu.
async fn remember_hostname(h: &SshHost) {
    if resolved(h).is_none() {
        if let Ok(e) = resolve(h).await {
            RESOLVED.lock().unwrap().insert(host_key(h), e);
        }
    }
}

/// Nom d'hôte, port et utilisateur effectifs (résolution de ~/.ssh/config via `ssh -G`).
async fn resolve(h: &SshHost) -> R<Effective> {
    let mut cmd = tokio::process::Command::new(exe("ssh"));
    cmd.arg("-G").args(common_args(h)).arg("--").arg(&h.host);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = cmd.output().await.map_err(|e| e.to_string())?;
    let mut e = parse_effective(&String::from_utf8_lossy(&out.stdout), &h.host);
    // Configuration illisible : un rebond n'est pas exclu.
    e.proxied |= !out.status.success();
    Ok(e)
}

/// Sortie de `ssh -G` (une option par ligne, noms en minuscules).
fn parse_effective(text: &str, host: &str) -> Effective {
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
    let set = |k: &str| get(k).is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
    Effective {
        hostname: get("hostname ").unwrap_or_else(|| host.to_string()),
        port: get("port ").and_then(|p| p.parse().ok()).unwrap_or(22),
        user: get("user ").filter(|u| !u.is_empty()),
        host_key_alias: get("hostkeyalias ").filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("none")),
        proxied: set("proxyjump ") || set("proxycommand "),
    }
}

/// Clés publiques de l'hôte (format known_hosts) et leurs empreintes SHA256.
async fn scan(h: &SshHost) -> R<(Vec<String>, Vec<String>)> {
    let Effective { hostname, port, .. } = resolve(h).await?;
    let mut ks = tokio::process::Command::new(exe("ssh-keyscan"));
    ks.args(["-T", "10", "-p", &port.to_string(), "--", &hostname]);
    #[cfg(windows)]
    ks.creation_flags(0x0800_0000);
    let out = ks.output().await.map_err(|e| format!("ssh-keyscan indisponible : {e}"))?;
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        return Ok((lines, Vec::new()));
    }
    let mut kg = tokio::process::Command::new(exe("ssh-keygen"));
    kg.args(["-l", "-f", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    kg.creation_flags(0x0800_0000);
    let mut child = kg.spawn().map_err(|e| e.to_string())?;
    let mut si = child.stdin.take().unwrap();
    si.write_all(lines.join("\n").as_bytes()).await.map_err(|e| e.to_string())?;
    drop(si);
    let fp = child.wait_with_output().await.map_err(|e| e.to_string())?;
    let fingerprints = String::from_utf8_lossy(&fp.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    Ok((lines, fingerprints))
}

/// Ajoute la clé de l'hôte à ~/.ssh/known_hosts, comme la réponse « yes » d'ssh.
pub async fn trust(h: &SshHost) -> R<()> {
    validate(h)?;
    let (lines, _) = scan(h).await.unwrap_or_default();
    if lines.is_empty() {
        // Rebond (ProxyJump…) : ssh-keyscan ne passe pas, on laisse ssh enregistrer la clé.
        ensure_askpass_safe(h).await?;
        let mut cmd = base_command(h, &["-o", "StrictHostKeyChecking=accept-new"]);
        cmd.arg("--").arg(&h.host).arg("true").stdin(Stdio::null());
        let out = cmd.output().await.map_err(|e| e.to_string())?;
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            return Err(connection_error(&e, h.uses_password()).unwrap_or_else(|| e.trim().to_string()));
        }
        return Ok(());
    }
    let dir = home().ok_or("Dossier personnel introuvable")?.join(".ssh");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join("known_hosts");
    let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    for l in lines {
        if !existing.contains(&l) {
            existing.push_str(&l);
            existing.push('\n');
        }
    }
    std::fs::write(&path, existing).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[derive(Serialize)]
pub struct DirListing {
    pub path: String,
    pub dirs: Vec<String>,
}

/// Liste les sous-dossiers d'un dossier distant (vide = dossier personnel).
pub async fn list_dirs(h: &SshHost, path: &str) -> R<DirListing> {
    let cd = if path.trim().is_empty() { "cd".to_string() } else { format!("cd -- {}", quote(path.trim())) };
    let script = format!(
        "{cd} 2>/dev/null || {{ echo 'Dossier introuvable' >&2; exit 2; }}\npwd\nfor d in .* *; do [ -d \"$d\" ] && [ \"$d\" != . ] && [ \"$d\" != .. ] && printf '%s\\n' \"$d\"; done; true"
    );
    let o = exec(h, &script, None, Duration::from_secs(30), None).await?;
    if o.code != Some(0) {
        return Err(o.stderr.trim().to_string());
    }
    let text = o.stdout_text();
    let mut lines = text.lines();
    let path = lines.next().unwrap_or("/").to_string();
    let mut dirs: Vec<String> = lines.map(str::to_owned).collect();
    dirs.sort_by_key(|d| (d.starts_with('.'), d.to_lowercase()));
    Ok(DirListing { path, dirs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("a b; rm -rf /"), "'a b; rm -rf /'");
    }

    /// La commande distante ne dépend pas du shell de connexion : fish lisait `\'` entre
    /// apostrophes comme une apostrophe échappée (injection), tcsh refusait les retours à la ligne.
    #[test]
    fn remote_command_is_login_shell_neutral() {
        let script = [r#"printf '%s|' "x\\'; touch PWN #" 'it'\''s'"#, r#"echo "$((1+1))" !! `echo ok`"#].join("\n");
        let cmd = remote_command(&script);
        assert!(!cmd.contains(['\\', '\n', '\r', '!', '`']), "{cmd}");
        assert_eq!(cmd.matches('\'').count(), 2, "{cmd}");
        #[cfg(unix)]
        {
            // Comme sshd : le shell de connexion (ici sh) reçoit la commande avec -c.
            let out = std::process::Command::new("sh").arg("-c").arg(&cmd).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "x\\'; touch PWN #|it's|2 !! ok\n");
            assert!(out.status.success());
        }
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let uid = unsafe { libc::getuid() };
        let base = std::env::temp_dir().join(format!("md-ctl-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).unwrap();
        let real = base.join("reel");
        assert_eq!(private_dir(real.clone(), uid), Some(real.clone()));
        // Lien vers un dossier à nous, fermé aux autres : refusé quand même.
        let link = base.join("lien");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(private_dir(link, uid), None);
        let open = base.join("ouvert");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(private_dir(open, uid), None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn hosts_cannot_inject_options() {
        let mut h = SshHost { host: "-oProxyCommand=evil".into(), ..Default::default() };
        assert!(validate(&h).is_err());
        h.host = "srv prod".into();
        assert!(validate(&h).is_err());
        h.host = "admin@10.0.0.5".into();
        assert!(validate(&h).is_ok());
        h.user = Some("-x".into());
        assert!(validate(&h).is_err());
    }

    #[test]
    fn prompt_identity_uses_effective_config() {
        let h = SshHost { host: "admin@Srv".into(), ..Default::default() };
        assert_eq!(identity(&h, None), (vec!["srv".to_string()], Some("admin".to_string())));
        let h = SshHost { host: "prod".into(), user: Some("Deploy".into()), ..Default::default() };
        assert_eq!(identity(&h, None), (vec!["prod".to_string()], Some("deploy".to_string())));
        let e = Effective { hostname: "10.0.0.5".into(), port: 22, user: Some("root".into()), host_key_alias: Some("prod-key".into()), proxied: false };
        let (hosts, user) = identity(&h, Some(&e));
        assert_eq!(hosts, ["10.0.0.5", "prod", "prod-key"]);
        assert_eq!(user.as_deref(), Some("root"));
    }

    #[tokio::test]
    async fn capped_reads_drain_everything() {
        let data = vec![7u8; MAX_STREAM_BYTES + 10];
        let mut buf = Vec::new();
        assert!(read_capped(&data[..], &mut buf).await);
        assert_eq!(buf.len(), MAX_STREAM_BYTES);
        let mut small = Vec::new();
        assert!(!read_capped(&b"abc"[..], &mut small).await);
        assert_eq!(small, b"abc");
        let mut err = String::from("oups");
        note_truncation(&mut err, true, false);
        assert!(err.starts_with("oups\n[… sortie standard tronquée"), "{err}");
        assert!(!err.contains("sortie d'erreur"));
    }

    #[test]
    fn openssh_versions_are_parsed() {
        assert_eq!(parse_openssh_version("OpenSSH_9.2p1 Debian-2+deb12u3, OpenSSL 3.0.15 3 Sep 2024"), Some((9, 2)));
        assert_eq!(parse_openssh_version("OpenSSH_for_Windows_8.1p1, LibreSSL 3.0.2"), Some((8, 1)));
        assert_eq!(parse_openssh_version("OpenSSH_for_Windows_9.5p1, LibreSSL 3.8.2"), Some((9, 5)));
        assert_eq!(parse_openssh_version("OpenSSH_10.0p2 Ubuntu-5"), Some((10, 0)));
        assert_eq!(parse_openssh_version("OpenSSH_8.4, LibreSSL 3.3.6"), Some((8, 4)));
        assert_eq!(parse_openssh_version("ssh: illegal option -- V"), None);
        assert_eq!(parse_openssh_version("OpenSSH_x.y"), None);
    }

    /// OpenSSH < 8.4 (ou inconnu) + rebond + mot de passe : refus d'office, message traduisible.
    #[test]
    fn old_openssh_with_a_bastion_fails_closed() {
        for v in [Some((8, 4)), Some((9, 2)), Some((10, 0))] {
            assert!(check_askpass_support(v, true).is_ok(), "{v:?}");
        }
        for v in [Some((8, 3)), Some((8, 1)), Some((7, 9)), None] {
            assert!(check_askpass_support(v, false).is_ok(), "sans rebond : {v:?}");
            let e = check_askpass_support(v, true).unwrap_err();
            assert!(e.starts_with(OPENSSH_OLD) && e.contains("8.4") && e.contains("clé"), "{e}");
        }
        assert!(check_askpass_support(Some((8, 1)), true).unwrap_err().starts_with("OPENSSH_OLD:8.1:"));
        assert!(check_askpass_support(None, true).unwrap_err().starts_with("OPENSSH_OLD::"));
    }

    #[test]
    fn bastions_are_detected_in_effective_config() {
        let base = "user admin\nhostname 10.0.0.5\nport 22\nhostkeyalias none\n";
        let e = parse_effective(base, "prod");
        assert!(!e.proxied && e.host_key_alias.is_none() && e.user.as_deref() == Some("admin"));
        assert!(!parse_effective(&format!("{base}proxycommand none\n"), "prod").proxied);
        assert!(parse_effective(&format!("{base}proxyjump bastion.example.org\n"), "prod").proxied);
        assert!(parse_effective(&format!("{base}proxycommand ssh -W %h:%p bastion\n"), "prod").proxied);
        assert_eq!(parse_effective("", "prod").hostname, "prod");
    }

    #[test]
    fn connection_errors_are_translated() {
        assert!(connection_error("Host key verification failed.", false).unwrap().starts_with("HOSTKEY:"));
        assert!(connection_error("user@h: Permission denied (publickey).", false).unwrap().contains("agent SSH"));
        assert!(connection_error("user@h: Permission denied (password).", true).unwrap().contains("mot de passe"));
        assert!(connection_error("ssh: Could not resolve hostname x", false).is_some());
    }
}
