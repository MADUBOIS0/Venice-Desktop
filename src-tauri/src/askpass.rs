//! Mots de passe et codes à usage unique (2FA) pour SSH, avec le client OpenSSH du système.
//!
//! OpenSSH appelle l'application elle-même comme programme `SSH_ASKPASS`. Ce processus
//! relaie l'invite à l'application par une connexion locale protégée par un jeton aléatoire.
//! L'application répond avec le mot de passe saisi dans le formulaire ou enregistré dans le
//! trousseau du système, ou bien demande à l'utilisateur (code 2FA, phrase secrète…).
//! Aucun secret ne passe par la ligne de commande, les variables d'environnement ou le disque.
//!
//! Le relais n'accepte que le client attendu :
//! - sous macOS/Linux, une socket Unix dans le dossier privé de l'application (0700, vérifié
//!   par `ssh::private_dir`) : aucun autre compte local ne peut s'y connecter, et l'identité du
//!   pair (`SO_PEERCRED`) doit être la nôtre. Repli sur TCP local si ce dossier est indisponible.
//!   Socket supprimée entre-temps (nettoyage de /tmp) : recréée avant la commande ssh suivante ;
//! - sous Windows (ou en repli), TCP sur 127.0.0.1, que tout compte local peut joindre : le jeton
//!   aléatoire est alors la seule barrière.
//!
//! Dans tous les cas, une connexion qui n'envoie pas sa requête à temps (ou ne lit pas la
//! réponse) est coupée : un client bloqué ne retient rien, et chaque connexion est traitée à part,
//! si bien qu'elle ne retarde jamais les invites légitimes.

use std::collections::HashMap;
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::ssh::SshHost;

const ENV_ADDR: &str = "MD_ASKPASS_ADDR";
const ENV_TOKEN: &str = "MD_ASKPASS_TOKEN";
const ENV_SESSION: &str = "MD_ASKPASS_SESSION";
const KEYRING_SERVICE: &str = "dev.r0mish.venice-desktop";
/// Temps laissé à l'utilisateur pour répondre à une invite.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(180);
/// Durée de vie d'une session (le temps de l'authentification, largement).
const SESSION_TTL: Duration = Duration::from_secs(600);
/// Délai pour recevoir la requête entière (le client l'envoie dès la connexion) ; au-delà, la
/// connexion est coupée. Total et non par lecture : un envoi octet par octet ne la prolonge pas.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Délai d'envoi de la réponse, et d'écriture de la requête côté client.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Taille maximale d'une requête.
const MAX_REQUEST_BYTES: u64 = 16 * 1024;
/// Préfixe de `MD_ASKPASS_ADDR` pour une socket Unix.
#[cfg(unix)]
const UNIX_PREFIX: &str = "unix:";

type R<T> = Result<T, String>;

struct Server {
    token: String,
    /// Adresse du relais (`unix:<chemin>` ou `127.0.0.1:<port>`), vide s'il n'écoute pas.
    addr: Mutex<String>,
}

static SERVER: OnceLock<Server> = OnceLock::new();

/// Affiche une invite dans l'interface (événement `ssh-prompt`) ; false si impossible.
type Emit = Box<dyn Fn(PromptEvent) -> bool + Send + Sync>;

/// Enregistré par `start`. Le relais (`listen`, `handle`, `answer`) ne référence jamais
/// `AppHandle` : `env_for` est appelé par chaque commande ssh, donc atteignable depuis les
/// tests, et l'exécutable de test Windows n'entraîne ainsi pas le moteur Tauri (wry, tao),
/// dont les imports (TaskDialogIndirect de comctl32 v6, sans manifeste dans un exécutable de
/// test) font échouer le chargement : STATUS_ENTRYPOINT_NOT_FOUND avant même `main`.
static EMIT: OnceLock<Emit> = OnceLock::new();

/// Une connexion ssh en cours d'authentification.
struct Session {
    host_id: String,
    label: String,
    /// Mot de passe saisi dans le formulaire (test de connexion), jamais écrit sur disque.
    secret: Option<String>,
    /// Noms du serveur attendu (en minuscules) : le mot de passe connu n'est donné qu'aux
    /// invites qui le mentionnent, jamais à un serveur de rebond (ProxyJump) par exemple.
    expect: Vec<String>,
    /// Utilisateur attendu dans l'invite (en minuscules), s'il est connu.
    user: Option<String>,
    /// Le mot de passe connu a déjà été proposé : une nouvelle invite signifie qu'il est refusé.
    tried: bool,
    /// L'utilisateur a annulé : les invites suivantes de cette connexion sont refusées d'office.
    cancelled: bool,
    created: Instant,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);
static PENDING: LazyLock<Mutex<HashMap<String, oneshot::Sender<Option<Answer>>>>> = LazyLock::new(Default::default);

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    session: String,
    prompt: String,
    confirm: bool,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    answer: Option<String>,
}

/// Réponse de l'utilisateur à une invite.
pub struct Answer {
    pub text: String,
    /// Enregistrer ce mot de passe dans le trousseau.
    pub save: bool,
}

/// Invite affichée par l'interface (événement `ssh-prompt`).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PromptEvent {
    id: String,
    host_id: String,
    host: String,
    prompt: String,
    /// Invite de mot de passe (enregistrable), sinon code, phrase secrète…
    password: bool,
    /// Le mot de passe précédent a été refusé.
    retry: bool,
}

fn keyring_entry(host_id: &str) -> R<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, &format!("ssh:{host_id}")).map_err(|e| e.to_string())
}

pub fn saved_password(host_id: &str) -> Option<String> {
    keyring_entry(host_id).ok()?.get_password().ok()
}

pub fn has_password(host_id: &str) -> bool {
    !host_id.is_empty() && saved_password(host_id).is_some()
}

pub fn save_password(host_id: &str, password: &str) -> R<()> {
    if host_id.is_empty() {
        return Err("Serveur non enregistré".into());
    }
    keyring_entry(host_id)?
        .set_password(password)
        .map_err(|e| format!("Trousseau du système indisponible : {e}"))
}

pub fn forget_password(host_id: &str) -> R<()> {
    match keyring_entry(host_id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Invite de mot de passe, par opposition à un code 2FA (« one-time password », « verification
/// code »…) ou à une phrase secrète de clé : seul un vrai mot de passe reçoit la valeur enregistrée.
fn is_password_prompt(prompt: &str) -> bool {
    let p = prompt.to_lowercase();
    let password = ["password", "mot de passe", "passwort", "contraseña"].iter().any(|w| p.contains(w));
    let other = ["passphrase", "one-time", "one time", "otp", "code", "token", "verification", "pin"].iter().any(|w| p.contains(w));
    password && !other
}

/// Démarre le relais local (au lancement de l'application).
pub fn start(app: AppHandle) {
    let _ = EMIT.set(Box::new(move |event| app.emit("ssh-prompt", event).is_ok()));
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let addr = listen().unwrap_or_default();
    let _ = SERVER.set(Server { token, addr: Mutex::new(addr) });
}

/// Ouvre le relais (socket Unix privée si possible, sinon TCP local) et renvoie son adresse.
/// Chaque connexion est traitée dans sa propre tâche.
fn listen() -> Option<String> {
    #[cfg(unix)]
    if let Some((listener, path)) = crate::ssh::control_dir().and_then(|d| bind_unix(&d)) {
        tauri::async_runtime::spawn(async move {
            let Ok(listener) = tokio::net::UnixListener::from_std(listener) else { return };
            let uid = unsafe { libc::getuid() };
            loop {
                let stream = match listener.accept().await {
                    Ok((s, _)) => s,
                    Err(_) => {
                        // Descripteurs épuisés (EMFILE) : pas de boucle active.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                // Défense en profondeur : le dossier est déjà fermé aux autres comptes.
                if !stream.peer_cred().is_ok_and(|c| c.uid() == uid) {
                    continue;
                }
                tauri::async_runtime::spawn(async move {
                    let _ = handle(stream).await;
                });
            }
        });
        return Some(format!("{UNIX_PREFIX}{}", path.display()));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| eprintln!("askpass : écoute locale impossible : {e}")).ok()?;
    listener.set_nonblocking(true).ok()?;
    let addr = listener.local_addr().ok()?.to_string();
    tauri::async_runtime::spawn(async move {
        let Ok(listener) = TcpListener::from_std(listener) else { return };
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(c) => c,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            tauri::async_runtime::spawn(async move {
                let _ = handle(stream).await;
            });
        }
    });
    Some(addr)
}

/// Le relais écoute-t-il encore à `addr` ? Une socket Unix peut disparaître (nettoyage de /tmp)
/// ou son dossier être remplacé : elle doit exister, être à nous et dans le dossier privé.
fn listener_alive(addr: &str) -> bool {
    #[cfg(unix)]
    if let Some(path) = addr.strip_prefix(UNIX_PREFIX) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let p = std::path::Path::new(path);
        let uid = unsafe { libc::getuid() };
        return crate::ssh::control_dir().is_some_and(|d| p.parent() == Some(d.as_path()))
            && std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid);
    }
    // TCP : vivant dès qu'une adresse est attribuée.
    !addr.is_empty()
}

/// Longueur maximale d'un chemin de socket Unix : `sun_path` fait 104 octets sous macOS et les
/// BSD (108 sous Linux), zéro final compris.
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 103;

/// Socket Unix du relais dans `dir` (dossier privé), fermée aux autres (0600). Les sockets
/// laissées par une instance précédente arrêtée sont supprimées. Chemin trop long pour
/// `sun_path` : None (repli sur TCP local et jeton).
#[cfg(unix)]
fn bind_unix(dir: &std::path::Path) -> Option<(std::os::unix::net::UnixListener, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("askpass-{}.sock", std::process::id()));
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return None;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            let stale = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("askpass-") && n.ends_with(".sock"));
            if stale && std::os::unix::net::UnixStream::connect(&p).is_err() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).ok()?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok()?;
    listener.set_nonblocking(true).ok()?;
    Some((listener, path))
}

/// Variables d'environnement à donner à `ssh` pour un hôte authentifié par mot de passe.
pub fn env_for(h: &SshHost) -> Vec<(String, String)> {
    let Some(server) = SERVER.get() else { return Vec::new() };
    let Ok(exe) = std::env::current_exe() else { return Vec::new() };
    let addr = {
        let mut addr = server.addr.lock().unwrap();
        if !listener_alive(&addr) {
            if let Some(a) = listen() {
                *addr = a;
            }
        }
        addr.clone()
    };
    let session = uuid::Uuid::new_v4().simple().to_string();
    let (expect, user) = crate::ssh::prompt_identity(h);
    {
        let mut sessions = SESSIONS.lock().unwrap();
        sessions.retain(|_, s| s.created.elapsed() < SESSION_TTL);
        sessions.insert(
            session.clone(),
            Session {
                host_id: h.id.clone(),
                label: if h.label.is_empty() { h.host.clone() } else { h.label.clone() },
                secret: h.secret.clone(),
                expect,
                user,
                tried: false,
                cancelled: false,
                created: Instant::now(),
            },
        );
    }
    let mut env = vec![
        ("SSH_ASKPASS".into(), exe.display().to_string()),
        ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
        (ENV_ADDR.into(), addr),
        (ENV_TOKEN.into(), server.token.clone()),
        (ENV_SESSION.into(), session),
    ];
    // OpenSSH < 8.4 (dont celui de Windows 10) ignore SSH_ASKPASS_REQUIRE et n'utilise
    // l'askpass que si DISPLAY est défini.
    if std::env::var_os("DISPLAY").is_none() {
        env.push(("DISPLAY".into(), ":0".into()));
    }
    env
}

/// Une invite relayée par le processus askpass.
async fn handle<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> R<()> {
    let (read, mut write) = tokio::io::split(stream);
    let server = SERVER.get().ok_or("relais non démarré")?;
    let req = read_request(read, &server.token, REQUEST_TIMEOUT).await?;
    let answer = if req.confirm { None } else { answer(&req.session, &req.prompt).await };
    let reply = serde_json::to_string(&Reply { answer }).unwrap_or_default();
    write_reply(&mut write, &reply, WRITE_TIMEOUT).await
}

/// Lit la requête (une ligne JSON) en `timeout` au plus, et vérifie le jeton.
async fn read_request<Rd: AsyncRead + Unpin>(read: Rd, token: &str, timeout: Duration) -> R<Request> {
    let mut line = String::new();
    tokio::time::timeout(timeout, BufReader::new(read.take(MAX_REQUEST_BYTES)).read_line(&mut line))
        .await
        .map_err(|_| "requête trop lente".to_string())?
        .map_err(|e| e.to_string())?;
    let req: Request = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    if !constant_eq(req.token.as_bytes(), token.as_bytes()) {
        return Err("jeton invalide".into());
    }
    Ok(req)
}

/// Envoie la réponse en `timeout` au plus : un client qui ne lit pas ne retient pas la tâche.
async fn write_reply<W: AsyncWrite + Unpin>(write: &mut W, reply: &str, timeout: Duration) -> R<()> {
    tokio::time::timeout(timeout, async {
        write.write_all(format!("{reply}\n").as_bytes()).await?;
        write.flush().await
    })
    .await
    .map_err(|_| "réponse non lue".to_string())?
    .map_err(|e| e.to_string())
}

async fn answer(session: &str, prompt: &str) -> Option<String> {
    let password = is_password_prompt(prompt);
    let (host_id, label, known, retry) = {
        let mut sessions = SESSIONS.lock().unwrap();
        let s = sessions.get_mut(session)?;
        if s.cancelled {
            return None;
        }
        let retry = password && s.tried;
        let known = if password && !s.tried && names_host(prompt, &s.expect, s.user.as_deref()) {
            s.secret.clone().or_else(|| saved_password(&s.host_id))
        } else {
            None
        };
        s.tried |= known.is_some();
        (s.host_id.clone(), s.label.clone(), known, retry)
    };
    if let Some(p) = known {
        return Some(p);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    PENDING.lock().unwrap().insert(id.clone(), tx);
    let event = PromptEvent { id: id.clone(), host_id: host_id.clone(), host: label, prompt: prompt.trim().to_string(), password, retry };
    if !EMIT.get().is_some_and(|emit| emit(event)) {
        PENDING.lock().unwrap().remove(&id);
        return None;
    }
    let reply = tokio::time::timeout(PROMPT_TIMEOUT, rx).await.ok().and_then(Result::ok).flatten();
    PENDING.lock().unwrap().remove(&id);
    if let Some(s) = SESSIONS.lock().unwrap().get_mut(session) {
        s.tried |= password;
        s.cancelled = reply.is_none();
    }
    let a = reply?;
    if password && a.save && !host_id.is_empty() {
        let _ = save_password(&host_id, &a.text);
    }
    Some(a.text)
}

/// Réponse de l'interface à une invite (`None` : annulée).
pub fn respond(id: &str, answer: Option<Answer>) {
    if let Some(tx) = PENDING.lock().unwrap().remove(id) {
        let _ = tx.send(answer);
    }
}

/// Le mot de passe connu n'est donné qu'aux invites qu'OpenSSH compose lui-même pour le
/// serveur attendu, reconnues en entier et non par simple recherche du nom :
/// - « user@hôte's password: » (authentification par mot de passe) ;
/// - « (user@hôte) <texte du serveur> » (keyboard-interactive, OpenSSH ≥ 8.4).
///
/// Le texte d'une invite keyboard-interactive est choisi par le serveur : un rebond (ProxyJump)
/// malveillant peut y écrire « admin@cible's password: », mais le client ssh qui s'y connecte le
/// préfixe alors de « (user@rebond) », qui ne correspond pas au serveur attendu.
/// `expect` et `user` sont en minuscules ; `user` n'est vérifié que s'il est connu.
fn names_host(prompt: &str, expect: &[String], user: Option<&str>) -> bool {
    let p = prompt.trim().to_lowercase();
    let who = if let Some(rest) = p.strip_prefix('(') {
        match rest.split_once(") ") {
            Some((who, _)) => who,
            None => return false,
        }
    } else if let Some(who) = p.strip_suffix("'s password:") {
        who
    } else {
        return false;
    };
    // « user@hôte » d'un seul tenant : rien d'autre ne doit précéder ni suivre.
    if who.chars().any(|c| c.is_whitespace() || c.is_control() || c == '(' || c == ')') {
        return false;
    }
    let Some((u, host)) = who.rsplit_once('@') else { return false };
    !u.is_empty() && user.is_none_or(|x| x == u) && expect.iter().any(|h| h == host)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Mode askpass : l'exécutable est lancé par `ssh` pour obtenir un mot de passe.
/// Renvoie le code de sortie, ou `None` en fonctionnement normal.
pub fn client_main() -> Option<i32> {
    let addr = std::env::var(ENV_ADDR).ok()?;
    let request = Request {
        token: std::env::var(ENV_TOKEN).unwrap_or_default(),
        session: std::env::var(ENV_SESSION).unwrap_or_default(),
        prompt: std::env::args().nth(1).unwrap_or_default(),
        confirm: std::env::var("SSH_ASKPASS_PROMPT").is_ok_and(|v| v == "confirm"),
    };
    let read_timeout = Some(PROMPT_TIMEOUT + Duration::from_secs(10));
    let ask = || -> std::io::Result<Option<String>> {
        #[cfg(unix)]
        if let Some(path) = addr.strip_prefix(UNIX_PREFIX) {
            let stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.set_read_timeout(read_timeout)?;
            stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
            return exchange(stream, &request);
        }
        let stream = std::net::TcpStream::connect_timeout(&addr.parse().map_err(std::io::Error::other)?, Duration::from_secs(5))?;
        stream.set_read_timeout(read_timeout)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        exchange(stream, &request)
    };
    match ask() {
        Ok(Some(answer)) => {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{answer}");
            let _ = out.flush();
            Some(0)
        }
        _ => Some(1),
    }
}

/// Côté client : envoie la requête, lit la réponse (une ligne JSON chacune).
fn exchange<S: Read + Write>(mut stream: S, request: &Request) -> std::io::Result<Option<String>> {
    stream.write_all(format!("{}\n", serde_json::to_string(request)?).as_bytes())?;
    stream.flush()?;
    let mut line = String::new();
    StdBufReader::new(stream.take(MAX_REQUEST_BYTES)).read_line(&mut line)?;
    Ok(serde_json::from_str::<Reply>(&line)?.answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_prompts_are_recognised() {
        assert!(is_password_prompt("admin@srv's password: "));
        assert!(is_password_prompt("Password:"));
        assert!(is_password_prompt("(admin@srv) Password: "));
        assert!(!is_password_prompt("Verification code: "));
        assert!(!is_password_prompt("Enter passphrase for key '/home/a/.ssh/id_ed25519': "));
        assert!(!is_password_prompt("One-time password (OATH) for `admin': "));
        assert!(!is_password_prompt("Enter your PIN: "));
    }

    /// Nécessite un trousseau (Secret Service, Keychain, Credential Manager) : `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn keyring_round_trip() {
        let id = format!("test-{}", uuid::Uuid::new_v4().simple());
        save_password(&id, "s3cret").unwrap();
        assert!(has_password(&id));
        assert_eq!(saved_password(&id).as_deref(), Some("s3cret"));
        forget_password(&id).unwrap();
        assert!(!has_password(&id));
    }

    #[test]
    fn saved_password_only_for_the_expected_server() {
        let expect = vec!["srv.example.org".to_string(), "10.0.0.5".to_string()];
        for user in [None, Some("admin")] {
            assert!(names_host("admin@srv.example.org's password: ", &expect, user));
            assert!(names_host("(admin@10.0.0.5) Password: ", &expect, user));
            assert!(names_host("(admin@SRV.example.org) Password: ", &expect, user));
            // Serveur de rebond, nom voisin, invite anonyme : on demande à l'utilisateur.
            assert!(!names_host("admin@bastion.example.org's password: ", &expect, user));
            assert!(!names_host("admin@10.0.0.50's password: ", &expect, user));
            assert!(!names_host("admin@srv.example.org.evil.net's password: ", &expect, user));
            assert!(!names_host("Password: ", &expect, user));
            // Texte choisi par un rebond malveillant (keyboard-interactive) : préfixé par son nom.
            assert!(!names_host("(admin@bastion.example.org) admin@srv.example.org's password: ", &expect, user));
            assert!(!names_host("(admin@bastion.example.org) (admin@srv.example.org) Password: ", &expect, user));
            assert!(!names_host("Please enter admin@srv.example.org's password: ", &expect, user));
            assert!(!names_host("admin@srv.example.org's password: (admin@srv.example.org) ", &expect, user));
            assert!(!names_host("@srv.example.org's password: ", &expect, user));
        }
        // Utilisateur connu : un autre compte sur le même serveur n'obtient rien.
        assert!(!names_host("root@srv.example.org's password: ", &expect, Some("admin")));
        assert!(!names_host("(root@10.0.0.5) Password: ", &expect, Some("admin")));
    }

    /// Invites réelles d'OpenSSH 9.2 (mot de passe seul, puis mot de passe + TOTP via PAM),
    /// et variantes hostiles : caractères de contrôle, espaces insécables, texte ajouté.
    #[test]
    fn real_and_hostile_prompts() {
        let expect = vec!["127.0.0.1".to_string()];
        let user = Some("mdtest");
        for p in ["mdtest@127.0.0.1's password: ", "(mdtest@127.0.0.1) Password: "] {
            assert!(is_password_prompt(p) && names_host(p, &expect, user), "{p}");
        }
        // Code 2FA : jamais le mot de passe enregistré, toujours l'utilisateur.
        assert!(!is_password_prompt("(mdtest@127.0.0.1) Verification code: "));
        // Confirmation de clé d'hôte : pas une invite de mot de passe.
        assert!(!is_password_prompt("Are you sure you want to continue connecting (yes/no/[fingerprint])? "));
        for p in [
            "(mdtest@127.0.0.1\r) Password: ",
            "(mdtest@127.0.0.1\u{a0}) Password: ",
            "(mdtest@127.0.0.1)\u{a0}Password: ",
            "mdtest@127.0.0.1\0's password: ",
            "mdtest@127.0.0.1's password:\0",
            "mdtest@127.0.0.1's password: x",
            "\u{1b}[2Kmdtest@127.0.0.1's password: ",
            "(mdtest@127.0.0.1",
            "(mdtest@127.0.0.1)Password: ",
            "evil@mdtest@127.0.0.1's password: ",
            "(mdtest@127.0.0.1@evil) Password: ",
            "mdtest@127.0.0.1:2223's password: ",
        ] {
            assert!(!names_host(p, &expect, user), "{p:?}");
        }
    }

    fn request_line(token: &str) -> String {
        let r = Request { token: token.into(), session: "s".into(), prompt: "Password: ".into(), confirm: false };
        format!("{}\n", serde_json::to_string(&r).unwrap())
    }

    /// N6 : un client qui se connecte sans rien envoyer, ou octet par octet, est coupé au délai.
    #[tokio::test]
    async fn stalled_clients_are_cut_off() {
        let t = Duration::from_millis(300);
        let (_client, server) = tokio::io::duplex(1024);
        let start = Instant::now();
        assert!(read_request(server, "jeton", t).await.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        // Envoi goutte à goutte : le délai est global, pas par lecture.
        let (mut client, server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            for b in request_line("jeton").bytes() {
                if client.write_all(&[b]).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let start = Instant::now();
        assert!(read_request(server, "jeton", t).await.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        // Client qui ne lit pas la réponse : écriture abandonnée au délai.
        let (_client, mut server) = tokio::io::duplex(64);
        assert!(write_reply(&mut server, &"x".repeat(10_000), t).await.is_err());
        // Requête complète : jeton vérifié.
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(request_line("jeton").as_bytes()).await.unwrap();
        assert_eq!(read_request(server, "jeton", t).await.unwrap().prompt, "Password: ");
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(request_line("autre").as_bytes()).await.unwrap();
        assert!(read_request(server, "jeton", t).await.is_err());
    }

    /// Socket Unix privée : fermée aux autres (0600), sockets mortes nettoyées, et une connexion
    /// bloquée ne retarde pas une invite légitime.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_relay_is_private_and_concurrent() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Dossier court : sous macOS, `temp_dir()` (/var/folders/…) dépasse la limite de `sun_path`.
        let dir = std::path::PathBuf::from("/tmp").join(format!("md-ap-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
        // Chemin trop long pour `sun_path` : pas de socket (repli TCP).
        assert!(bind_unix(&dir.join("x".repeat(MAX_SOCKET_PATH))).is_none());
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dead = dir.join("askpass-1.sock");
        // Socket morte : fichier de socket sans écoute en flux. Datagramme plutôt qu'un
        // UnixListener fermé : un test voisin qui lance un processus pourrait hériter de ce
        // dernier entre fork et exec, et la connexion réussirait alors.
        drop(std::os::unix::net::UnixDatagram::bind(&dead).unwrap());
        let (listener, path) = bind_unix(&dir).unwrap();
        assert!(!dead.exists(), "socket morte non supprimée");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(s);
                    if read_request(read, "jeton", Duration::from_secs(3)).await.is_ok() {
                        let reply = serde_json::to_string(&Reply { answer: Some("ok".into()) }).unwrap();
                        let _ = write_reply(&mut write, &reply, WRITE_TIMEOUT).await;
                    }
                });
            }
        });
        // Connexion muette, puis client légitime : servi tout de suite.
        let _stalled = tokio::net::UnixStream::connect(&path).await.unwrap();
        let start = Instant::now();
        let p = path.clone();
        let answer = tokio::task::spawn_blocking(move || {
            let s = std::os::unix::net::UnixStream::connect(&p).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = Request { token: "jeton".into(), session: "s".into(), prompt: "p".into(), confirm: false };
            exchange(s, &req).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(answer.as_deref(), Some("ok"));
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        // Hors du dossier privé : jamais considérée comme le relais.
        assert!(!listener_alive(&format!("{UNIX_PREFIX}{}", path.display())));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Socket du relais supprimée (nettoyage de /tmp, dossier vidé) : détectée, donc recréée.
    #[cfg(unix)]
    #[test]
    fn vanished_relay_socket_is_detected() {
        assert!(!listener_alive(""));
        assert!(listener_alive("127.0.0.1:4242"));
        let dir = crate::ssh::control_dir().unwrap();
        let (listener, path) = bind_unix(&dir).unwrap();
        let addr = format!("{UNIX_PREFIX}{}", path.display());
        assert!(listener_alive(&addr));
        std::fs::remove_file(&path).unwrap();
        assert!(!listener_alive(&addr));
        // Fichier ordinaire au même nom : pas une socket.
        std::fs::write(&path, "").unwrap();
        assert!(!listener_alive(&addr));
        std::fs::remove_file(&path).unwrap();
        drop(listener);
    }

    #[test]
    fn token_comparison() {
        assert!(constant_eq(b"abc", b"abc"));
        assert!(!constant_eq(b"abc", b"abd"));
        assert!(!constant_eq(b"abc", b"ab"));
    }
}
