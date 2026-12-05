//! Client MCP (Model Context Protocol) minimal : transports stdio et Streamable HTTP,
//! compatible avec les serveurs « modernes » (2026-07-28, sans état) et « legacy »
//! (poignée de main `initialize`, 2025-11-25 et antérieurs).
//!
//! Configuration au format de Claude Desktop :
//! `{"mcpServers": {"nom": {"command": "npx", "args": [...], "env": {...}} | {"url": "...", "headers": {...}}}}`

use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex};

type R<T> = Result<T, String>;

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSION: &str = "2025-11-25";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Taille maximale d'une réponse HTTP (JSON ou flux SSE) d'un serveur MCP.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Pages `tools/list` au plus (un serveur pourrait renvoyer un `nextCursor` sans fin).
const MAX_TOOL_PAGES: usize = 50;
/// Outils retenus au plus par serveur.
const MAX_TOOLS: usize = 1000;
/// Schéma d'entrée (JSON sérialisé) au-delà duquel l'outil n'est pas proposé au modèle.
const MAX_SCHEMA_BYTES: usize = 16 * 1024;
/// Longueur maximale (en caractères) d'un résultat d'outil transmis au modèle.
const MAX_RESULT_CHARS: usize = 100_000;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub mcp_servers: HashMap<String, ServerConfig>,
}

pub fn parse_config(text: &str) -> R<McpConfig> {
    if text.trim().is_empty() {
        return Ok(McpConfig::default());
    }
    let cfg: McpConfig = serde_json::from_str(text).map_err(|e| format!("JSON invalide : {e}"))?;
    for (name, s) in &cfg.mcp_servers {
        match (&s.command, &s.url) {
            (Some(_), None) | (None, Some(_)) => {}
            _ => return Err(format!("Serveur « {name} » : indiquez soit `command`, soit `url`")),
        }
    }
    Ok(cfg)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    /// Nom exposé au modèle (`mcp_<serveur>_<outil>`).
    pub exposed: String,
    pub name: String,
    pub description: String,
    #[serde(skip)]
    pub schema: Value,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub name: String,
    pub state: &'static str, // starting | ready | error | disabled
    pub error: Option<String>,
    pub transport: &'static str,
    pub protocol: Option<String>,
    pub tools: Vec<ToolInfo>,
}

// ------------------------------------------------------------------ transports

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Value>>>>;

struct Stdio_ {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    child: Mutex<Child>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
}

struct Http {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    session_id: StdMutex<Option<String>>,
}

enum Transport {
    Stdio(Box<Stdio_>),
    Http(Http),
}

#[derive(Clone, PartialEq)]
enum Era {
    Modern(String),
    Legacy(String),
}

struct Conn {
    transport: Transport,
    era: StdMutex<Era>,
    next_id: AtomicU64,
}

/// Erreur JSON-RPC renvoyée par le serveur.
struct RpcError {
    code: i64,
    message: String,
    data: Value,
}

enum CallError {
    Rpc(RpcError),
    Other(String),
}

impl From<String> for CallError {
    fn from(s: String) -> Self {
        CallError::Other(s)
    }
}

impl CallError {
    fn text(self) -> String {
        match self {
            CallError::Rpc(e) => format!("{} (code {})", e.message, e.code),
            CallError::Other(s) => s,
        }
    }
}

fn client_info() -> Value {
    json!({ "name": "venice-desktop", "version": env!("CARGO_PKG_VERSION") })
}

/// Encodage des valeurs d'en-tête non ASCII (spécification 2026-07-28).
fn header_value(s: &str) -> String {
    use base64::Engine;
    if s.chars().all(|c| c.is_ascii_graphic() || c == ' ') && !s.starts_with(' ') && !s.ends_with(' ') {
        s.to_owned()
    } else {
        format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(s))
    }
}

/// Analyse incrémentale d'un flux SSE : chaque morceau n'est lu qu'une fois, seule la
/// ligne en cours et les données de l'événement en cours sont conservées.
#[derive(Default)]
struct SseParser {
    /// Ligne incomplète (octets : un caractère UTF-8 peut être coupé entre deux morceaux).
    line: Vec<u8>,
    /// Champs `data:` de l'événement en cours.
    data: String,
}

impl SseParser {
    /// Ajoute un morceau du flux ; renvoie la réponse JSON-RPC d'identifiant `id` dès
    /// qu'un événement complet la contient.
    fn feed(&mut self, chunk: &[u8], id: u64) -> Option<Value> {
        let mut rest = chunk;
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            self.line.extend_from_slice(&rest[..pos]);
            rest = &rest[pos + 1..];
            let line = std::mem::take(&mut self.line);
            if let Some(v) = self.end_line(&line, id) {
                return Some(v);
            }
        }
        self.line.extend_from_slice(rest);
        None
    }

    /// Fin du flux : la dernière ligne et le dernier événement peuvent être sans terminaison.
    fn finish(&mut self, id: u64) -> Option<Value> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            if let Some(v) = self.end_line(&line, id) {
                return Some(v);
            }
        }
        self.dispatch(id)
    }

    fn end_line(&mut self, line: &[u8], id: u64) -> Option<Value> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return self.dispatch(id);
        }
        if let Some(d) = line.strip_prefix(b"data:") {
            self.data.push_str(String::from_utf8_lossy(d).trim_start());
            self.data.push('\n');
        }
        None
    }

    /// Ligne vide : fin de l'événement en cours.
    fn dispatch(&mut self, id: u64) -> Option<Value> {
        if self.data.is_empty() {
            return None;
        }
        let data = std::mem::take(&mut self.data);
        serde_json::from_str::<Value>(data.trim()).ok().filter(|v| v["id"].as_u64() == Some(id))
    }
}

fn too_large() -> String {
    format!("Réponse du serveur MCP trop volumineuse (plus de {} Mo)", MAX_BODY_BYTES / (1024 * 1024))
}

/// Corps d'une réponse JSON, limité à `MAX_BODY_BYTES`.
async fn read_body_capped(resp: reqwest::Response) -> R<String> {
    if resp.content_length().is_some_and(|n| n > MAX_BODY_BYTES as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Tronque `s` à `max` caractères (sans couper un caractère UTF-8) avec une note.
fn truncate_chars(mut s: String, max: usize) -> String {
    if let Some((cut, _)) = s.char_indices().nth(max) {
        let total = s.chars().count();
        s.truncate(cut);
        s.push_str(&format!("\n\n[… résultat tronqué : {max} caractères affichés sur {total}]"));
    }
    s
}

impl Conn {
    fn era(&self) -> Era {
        self.era.lock().unwrap().clone()
    }

    async fn send_raw(&self, msg: &Value, method: &str, name: Option<&str>, timeout: Duration) -> Result<Option<Value>, CallError> {
        let id = msg["id"].as_u64();
        match &self.transport {
            Transport::Stdio(s) => {
                let rx = id.map(|id| {
                    let (tx, rx) = oneshot::channel();
                    s.pending.lock().unwrap().insert(id, tx);
                    rx
                });
                let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
                line.push('\n');
                {
                    let mut stdin = s.stdin.lock().await;
                    stdin.write_all(line.as_bytes()).await.map_err(|e| format!("Serveur arrêté : {e}"))?;
                    stdin.flush().await.map_err(|e| e.to_string())?;
                }
                let Some(rx) = rx else { return Ok(None) };
                match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(v)) => Ok(Some(v)),
                    Ok(Err(_)) => Err(CallError::Other(format!("Le serveur s'est arrêté. {}", self.stderr_tail()))),
                    Err(_) => {
                        s.pending.lock().unwrap().remove(&id.unwrap());
                        Err(CallError::Other("Délai de réponse dépassé".into()))
                    }
                }
            }
            Transport::Http(h) => {
                let mut req = h
                    .client
                    .post(&h.url)
                    .timeout(timeout)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream")
                    .header("Mcp-Method", method);
                let version = match self.era() {
                    Era::Modern(v) | Era::Legacy(v) => v,
                };
                req = req.header("MCP-Protocol-Version", version);
                if let Some(n) = name {
                    req = req.header("Mcp-Name", header_value(n));
                }
                if let Some(sid) = h.session_id.lock().unwrap().clone() {
                    req = req.header("Mcp-Session-Id", sid);
                }
                for (k, v) in &h.headers {
                    req = req.header(k, v);
                }
                let resp = req.json(msg).send().await.map_err(|e| format!("Connexion impossible : {e}"))?;
                // Redirections refusées (client sans suivi) : elles transmettraient les en-têtes
                // d'authentification configurés à un autre hôte, éventuellement en clair ou local.
                if resp.status().is_redirection() {
                    let dest = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|l| l.to_str().ok())
                        .map(|l| format!(" vers {}", l.chars().take(200).collect::<String>()))
                        .unwrap_or_default();
                    return Err(CallError::Other(format!(
                        "Le serveur MCP a répondu par une redirection (HTTP {}){dest} : redirections refusées, indiquez l'URL finale dans la configuration",
                        resp.status()
                    )));
                }
                if let Some(sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                    *h.session_id.lock().unwrap() = Some(sid.to_owned());
                }
                let status = resp.status();
                let is_sse = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|c| c.contains("text/event-stream"));
                let Some(id) = id else { return Ok(None) };
                let body = if is_sse {
                    // Lecture du flux jusqu'à la réponse correspondant à notre requête,
                    // analysée au fil de l'eau et limitée en taille.
                    let mut parser = SseParser::default();
                    let mut received = 0usize;
                    let mut stream = resp.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.map_err(|e| e.to_string())?;
                        received += chunk.len();
                        if received > MAX_BODY_BYTES {
                            return Err(CallError::Other(too_large()));
                        }
                        if let Some(v) = parser.feed(&chunk, id) {
                            return Ok(Some(v));
                        }
                    }
                    if let Some(v) = parser.finish(id) {
                        return Ok(Some(v));
                    }
                    return Err(CallError::Other(format!("Flux SSE terminé sans réponse (HTTP {status})")));
                } else {
                    read_body_capped(resp).await?
                };
                match serde_json::from_str::<Value>(&body) {
                    Ok(v) if v.get("result").is_some() || v.get("error").is_some() => Ok(Some(v)),
                    _ if status == reqwest::StatusCode::UNAUTHORIZED => Err(CallError::Other(
                        "Authentification requise (401) : ajoutez un en-tête Authorization dans la configuration".into(),
                    )),
                    _ => Err(CallError::Other(format!("HTTP {status} : {}", body.chars().take(300).collect::<String>()))),
                }
            }
        }
    }

    async fn request_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut params = if params.is_object() { params } else { json!({}) };
        if let Era::Modern(v) = self.era() {
            let meta = params.as_object_mut().unwrap().entry("_meta").or_insert_with(|| json!({}));
            meta["io.modelcontextprotocol/protocolVersion"] = json!(v);
            meta["io.modelcontextprotocol/clientInfo"] = client_info();
            meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
        }
        let name = params["name"].as_str().map(str::to_owned);
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let resp = self.send_raw(&msg, method, name.as_deref(), timeout).await?.ok_or("Réponse vide".to_string())?;
        if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
            return Err(CallError::Rpc(RpcError {
                code: err["code"].as_i64().unwrap_or(0),
                message: err["message"].as_str().unwrap_or("erreur").to_owned(),
                data: err["data"].clone(),
            }));
        }
        Ok(resp["result"].clone())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, CallError> {
        self.request_timeout(method, params, REQUEST_TIMEOUT).await
    }

    async fn notify(&self, method: &str) -> R<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        self.send_raw(&msg, method, None, REQUEST_TIMEOUT).await.map(|_| ()).map_err(CallError::text)
    }

    fn stderr_tail(&self) -> String {
        match &self.transport {
            Transport::Stdio(s) => {
                let tail: Vec<String> = s.stderr_tail.lock().unwrap().iter().cloned().collect();
                if tail.is_empty() { String::new() } else { format!("Sortie d'erreur :\n{}", tail.join("\n")) }
            }
            Transport::Http(_) => String::new(),
        }
    }

    /// Détermine la génération du serveur, puis effectue la poignée de main si besoin.
    async fn handshake(&self) -> R<()> {
        match self.request_timeout("server/discover", json!({}), PROBE_TIMEOUT).await {
            Ok(res) => {
                let versions: Vec<&str> = res["supportedVersions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if versions.contains(&MODERN_VERSION) {
                    return Ok(());
                }
                // Serveur double génération ne proposant que des versions legacy.
            }
            Err(CallError::Rpc(e)) if e.code == -32022 => {
                let supported: Vec<String> = e.data["supported"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
                if supported.iter().any(|v| v.as_str() >= MODERN_VERSION) {
                    return Err(format!("Versions MCP proposées non prises en charge : {}", supported.join(", ")));
                }
            }
            Err(_) => {}
        }
        *self.era.lock().unwrap() = Era::Legacy(LEGACY_VERSION.into());
        let res = self
            .request(
                "initialize",
                json!({ "protocolVersion": LEGACY_VERSION, "capabilities": {}, "clientInfo": client_info() }),
            )
            .await
            .map_err(|e| format!("{} {}", e.text(), self.stderr_tail()))?;
        if let Some(v) = res["protocolVersion"].as_str() {
            *self.era.lock().unwrap() = Era::Legacy(v.to_owned());
        }
        self.notify("notifications/initialized").await
    }

    async fn list_tools(&self) -> R<Vec<(String, String, Value)>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        // Curseurs déjà vus : un serveur qui boucle sur le même curseur est arrêté net.
        let mut seen = HashSet::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let res = self.request("tools/list", params).await.map_err(CallError::text)?;
            for t in res["tools"].as_array().into_iter().flatten() {
                let Some(name) = t["name"].as_str() else { continue };
                let desc = t["description"].as_str().or(t["title"].as_str()).unwrap_or_default().to_owned();
                let schema = if t["inputSchema"].is_object() { t["inputSchema"].clone() } else { json!({ "type": "object", "properties": {} }) };
                // Schéma démesuré : il gonflerait chaque requête au modèle, l'outil est écarté.
                if schema.to_string().len() > MAX_SCHEMA_BYTES {
                    continue;
                }
                out.push((name.to_owned(), desc, schema));
                // Plafond vérifié à chaque outil : une seule page peut en contenir des
                // centaines de milliers (nommées ensuite sous le verrou des serveurs).
                if out.len() >= MAX_TOOLS {
                    return Ok(out);
                }
            }
            let Some(next) = res["nextCursor"].as_str().map(str::to_owned) else { break };
            if !seen.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }
        Ok(out)
    }

    async fn shutdown(&self) {
        if let Transport::Stdio(s) = &self.transport {
            let _ = s.child.lock().await.kill().await;
        }
    }
}

async fn connect_stdio(cfg: &ServerConfig) -> R<Conn> {
    let command = cfg.command.as_deref().unwrap_or_default();
    #[cfg(windows)]
    let mut cmd = {
        // `cmd /C` pour trouver npx.cmd, uvx.exe… via le PATH.
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(command).args(&cfg.args);
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio::process::Command::new(command);
        c.args(&cfg.args);
        c
    };
    cmd.envs(&cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Impossible de lancer « {command} » : {e}"))?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let pending: Pending = Default::default();
    let stderr_tail: Arc<StdMutex<VecDeque<String>>> = Default::default();

    // Lecture de stdout : routage des réponses, réponse aux requêtes du serveur.
    {
        let pending = pending.clone();
        let stdin = stdin.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                match (msg.get("id").filter(|i| !i.is_null()), msg["method"].as_str()) {
                    (Some(id), None) => {
                        if let Some(tx) = id.as_u64().and_then(|id| pending.lock().unwrap().remove(&id)) {
                            let _ = tx.send(msg);
                        }
                    }
                    (Some(id), Some(method)) => {
                        let reply = match method {
                            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                            "roots/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "roots": [] } }),
                            _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Non pris en charge" } }),
                        };
                        let mut s = stdin.lock().await;
                        let _ = s.write_all(format!("{reply}\n").as_bytes()).await;
                        let _ = s.flush().await;
                    }
                    _ => {} // notifications : ignorées
                }
            }
            // Processus terminé : on réveille les requêtes en attente.
            pending.lock().unwrap().clear();
        });
    }
    {
        let tail = stderr_tail.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut t = tail.lock().unwrap();
                t.push_back(line);
                if t.len() > 20 {
                    t.pop_front();
                }
            }
        });
    }
    Ok(Conn {
        transport: Transport::Stdio(Box::new(Stdio_ { stdin, pending, child: Mutex::new(child), stderr_tail })),
        era: StdMutex::new(Era::Modern(MODERN_VERSION.into())),
        next_id: AtomicU64::new(1),
    })
}

fn connect_http(cfg: &ServerConfig) -> R<Conn> {
    let url = cfg.url.clone().unwrap_or_default();
    crate::venice::validate_base_url(&url)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        // Pas de suivi automatique : les en-têtes de `cfg.headers` (clé d'API…) seraient
        // renvoyés à l'hôte de destination, y compris en HTTP ou sur le réseau local.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    Ok(Conn {
        transport: Transport::Http(Http { client, url, headers: cfg.headers.clone(), session_id: StdMutex::new(None) }),
        era: StdMutex::new(Era::Modern(MODERN_VERSION.into())),
        next_id: AtomicU64::new(1),
    })
}

// ------------------------------------------------------------------ gestionnaire

struct Server {
    name: String,
    transport: &'static str,
    state: StdMutex<(&'static str, Option<String>)>,
    tools: StdMutex<Vec<ToolInfo>>,
    conn: Mutex<Option<Arc<Conn>>>,
}

#[derive(Default)]
pub struct McpManager {
    servers: StdMutex<Vec<Arc<Server>>>,
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

/// Attribution des noms exposés à l'API (`^[a-zA-Z0-9_-]{1,64}$`), uniques.
///
/// Schéma : `mcp_<serveur>_<outil>` tronqué à 60 caractères, puis en cas de collision
/// `<base>2`, `<base>3`… (premier candidat libre). Coût linéaire : les noms pris sont dans un
/// `HashSet`, et chaque base reprend au dernier suffixe essayé. Comme l'ensemble des noms pris
/// ne fait que grandir, les candidats déjà écartés le restent : le résultat est identique à
/// une recherche depuis le début.
#[derive(Default)]
struct NameAllocator {
    taken: HashSet<String>,
    /// Prochain suffixe à essayer par base (1 = la base elle-même).
    next: HashMap<String, usize>,
}

impl NameAllocator {
    fn exposed_name(&mut self, server: &str, tool: &str) -> String {
        let base: String = format!("mcp_{}_{}", sanitize(server), sanitize(tool)).chars().take(60).collect();
        let i = self.next.entry(base.clone()).or_insert(1);
        loop {
            let name = if *i == 1 { base.clone() } else { format!("{base}{i}") };
            *i += 1;
            if self.taken.insert(name.clone()) {
                return name;
            }
        }
    }
}

fn result_to_text(res: &Value) -> (String, bool) {
    let is_error = res["isError"].as_bool().unwrap_or(false);
    if res["resultType"] == "input_required" {
        return ("Le serveur demande une interaction (input_required) non prise en charge par ce client.".into(), true);
    }
    let mut parts = Vec::new();
    for c in res["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("text") => parts.push(c["text"].as_str().unwrap_or_default().to_owned()),
            Some("image") => parts.push(format!("[image {}]", c["mimeType"].as_str().unwrap_or(""))),
            Some("audio") => parts.push("[audio]".into()),
            Some("resource") => {
                let r = &c["resource"];
                parts.push(r["text"].as_str().map(str::to_owned).unwrap_or_else(|| format!("[ressource {}]", r["uri"].as_str().unwrap_or(""))));
            }
            Some("resource_link") => parts.push(format!("[lien] {} {}", c["name"].as_str().unwrap_or(""), c["uri"].as_str().unwrap_or(""))),
            _ => {}
        }
    }
    if parts.is_empty() && !res["structuredContent"].is_null() {
        parts.push(res["structuredContent"].to_string());
    }
    (truncate_chars(parts.join("\n"), MAX_RESULT_CHARS), is_error)
}

impl McpManager {
    pub async fn restart(self: &Arc<Self>, cfg: McpConfig) {
        self.shutdown().await;
        let mut entries: Vec<_> = cfg.mcp_servers.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let servers: Vec<(Arc<Server>, ServerConfig)> = entries
            .into_iter()
            .map(|(name, sc)| {
                let server = Arc::new(Server {
                    name,
                    transport: if sc.url.is_some() { "http" } else { "stdio" },
                    state: StdMutex::new(if sc.disabled { ("disabled", None) } else { ("starting", None) }),
                    tools: Default::default(),
                    conn: Mutex::new(None),
                });
                (server, sc)
            })
            .collect();
        // La liste doit être publiée avant que les connexions n'aboutissent (assign_names).
        *self.servers.lock().unwrap() = servers.iter().map(|(s, _)| s.clone()).collect();
        for (server, sc) in servers {
            if sc.disabled {
                continue;
            }
            let me = self.clone();
            tauri::async_runtime::spawn(async move {
                let result = async {
                    let conn = if sc.url.is_some() { connect_http(&sc)? } else { connect_stdio(&sc).await? };
                    conn.handshake().await?;
                    let tools = conn.list_tools().await?;
                    Ok::<_, String>((conn, tools))
                }
                .await;
                match result {
                    Ok((conn, tools)) => {
                        *server.conn.lock().await = Some(Arc::new(conn));
                        *server.tools.lock().unwrap() = tools
                            .into_iter()
                            .map(|(name, description, schema)| ToolInfo { exposed: String::new(), name, description, schema })
                            .collect();
                        *server.state.lock().unwrap() = ("ready", None);
                    }
                    Err(e) => *server.state.lock().unwrap() = ("error", Some(e)),
                }
                me.assign_names();
            });
        }
    }

    fn assign_names(&self) {
        let servers = self.servers.lock().unwrap();
        let mut names = NameAllocator::default();
        for s in servers.iter() {
            for t in s.tools.lock().unwrap().iter_mut() {
                t.exposed = names.exposed_name(&s.name, &t.name);
            }
        }
    }

    pub async fn shutdown(&self) {
        let servers: Vec<_> = std::mem::take(&mut *self.servers.lock().unwrap());
        for s in servers {
            if let Some(c) = s.conn.lock().await.take() {
                c.shutdown().await;
            }
        }
    }

    pub fn status(&self) -> Vec<ServerStatus> {
        self.servers
            .lock()
            .unwrap()
            .iter()
            .map(|s| {
                let (state, error) = s.state.lock().unwrap().clone();
                let protocol = s.conn.try_lock().ok().and_then(|c| {
                    c.as_ref().map(|c| match c.era() {
                        Era::Modern(v) => v,
                        Era::Legacy(v) => format!("{v} (legacy)"),
                    })
                });
                ServerStatus { name: s.name.clone(), state, error, transport: s.transport, protocol, tools: s.tools.lock().unwrap().clone() }
            })
            .collect()
    }

    /// Définitions d'outils au format OpenAI pour tous les serveurs prêts.
    pub fn tool_definitions(&self) -> Vec<Value> {
        self.status()
            .into_iter()
            .filter(|s| s.state == "ready")
            .flat_map(|s| {
                let server = s.name.clone();
                s.tools.into_iter().filter(|t| !t.exposed.is_empty()).map(move |t| {
                    let mut desc = format!("[MCP {server}] {}", t.description);
                    if desc.len() > 1000 {
                        let mut cut = 1000;
                        while !desc.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        desc.truncate(cut);
                    }
                    json!({ "type": "function", "function": { "name": t.exposed, "description": desc, "parameters": t.schema } })
                })
            })
            .collect()
    }

    pub async fn call(&self, exposed: &str, arguments: Map<String, Value>) -> R<(String, bool)> {
        let found = self.servers.lock().unwrap().iter().find_map(|s| {
            s.tools.lock().unwrap().iter().find(|t| t.exposed == exposed).map(|t| (s.clone(), t.name.clone()))
        });
        let (server, tool) = found.ok_or_else(|| format!("Outil MCP inconnu : {exposed}"))?;
        let conn = server.conn.lock().await.clone().ok_or("Serveur MCP non connecté")?;
        let res = conn
            .request("tools/call", json!({ "name": tool, "arguments": arguments }))
            .await
            .map_err(CallError::text)?;
        Ok(result_to_text(&res))
    }
}

/// Les applications graphiques macOS/Linux n'héritent pas du PATH du shell
/// (Homebrew, nvm, ~/.local/bin…) : on le récupère une fois au démarrage.
#[cfg(unix)]
pub fn fix_path_env() {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = std::process::Command::new(shell)
            .args(["-ilc", "printf '__PATH__%s__PATH__' \"$PATH\""])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let _ = tx.send(out);
    });
    if let Ok(Ok(out)) = rx.recv_timeout(Duration::from_secs(3)) {
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some(path) = s.split("__PATH__").nth(1).filter(|p| !p.is_empty()) {
            std::env::set_var("PATH", path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_accepts_claude_desktop_format() {
        let cfg = parse_config(r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","x"]},"web":{"url":"https://a.b/mcp","headers":{"Authorization":"Bearer t"}}}}"#).unwrap();
        assert_eq!(cfg.mcp_servers.len(), 2);
        assert!(parse_config(r#"{"mcpServers":{"bad":{}}}"#).is_err());
    }

    #[test]
    fn exposed_names_are_valid_and_unique() {
        let mut names = NameAllocator::default();
        let a = names.exposed_name("my server", "read.file");
        assert_eq!(a, "mcp_my_server_read_file");
        let b = names.exposed_name("my server", "read.file");
        assert_eq!(b, "mcp_my_server_read_file2");
        assert!(names.exposed_name(&"x".repeat(100), "t").len() <= 64);
    }

    /// Ancienne attribution (quadratique), conservée comme référence du schéma de nommage.
    fn reference_names(tools: &[(&str, &str)]) -> Vec<String> {
        let mut taken: Vec<String> = Vec::new();
        for (server, tool) in tools {
            let base: String = format!("mcp_{}_{}", sanitize(server), sanitize(tool)).chars().take(60).collect();
            let mut name = base.clone();
            let mut i = 2;
            while taken.contains(&name) {
                name = format!("{base}{i}");
                i += 1;
            }
            taken.push(name);
        }
        taken
    }

    fn allocated_names(tools: &[(&str, &str)]) -> Vec<String> {
        let mut names = NameAllocator::default();
        tools.iter().map(|(s, t)| names.exposed_name(s, t)).collect()
    }

    #[test]
    fn name_allocation_matches_reference_on_collisions() {
        let long = "y".repeat(80);
        let cases: Vec<Vec<(&str, &str)>> = vec![
            // Doublons simples.
            vec![("s", "t"), ("s", "t"), ("s", "t")],
            // Nom littéral déjà suffixé, avant et après les doublons.
            vec![("s", "t2"), ("s", "t"), ("s", "t"), ("s", "t"), ("s", "t3")],
            vec![("s", "t"), ("s", "t"), ("s", "t2"), ("s", "t"), ("s", "t22"), ("s", "t2")],
            // Chevauchement entre bases : « t1 » + « 2 » = « t12 » = « t » + « 12 ».
            vec![("s", "t1"), ("s", "t1"), ("s", "t12"), ("s", "t")]
                .into_iter()
                .chain(std::iter::repeat_n(("s", "t"), 12))
                .chain([("s", "t1"), ("s", "t12")])
                .collect(),
            // Assainissement : caractères différents, même nom exposé.
            vec![("my server", "read.file"), ("my_server", "read_file"), ("my-server", "read file"), ("my server", "read.file")],
            // Troncature à 60 caractères : bases identiques au-delà.
            vec![(long.as_str(), "a"), (long.as_str(), "b"), (long.as_str(), "a"), ("s", "t")],
        ];
        for tools in &cases {
            let got = allocated_names(tools);
            assert_eq!(got, reference_names(tools), "{tools:?}");
            assert_eq!(got.iter().collect::<HashSet<_>>().len(), got.len());
            assert!(got.iter().all(|n| (1..=64).contains(&n.len())));
        }
        assert_eq!(allocated_names(&[("s", "t"), ("s", "t"), ("s", "t")]), ["mcp_s_t", "mcp_s_t2", "mcp_s_t3"]);
    }

    #[test]
    fn name_allocation_is_linear_for_identical_tools() {
        // MAX_TOOLS outils au même nom : même suite que la référence (base, base2, base3…),
        // obtenue sans délai (l'ancienne version prenait ~1,2 s en debug sous le verrou).
        let tools: Vec<(&str, &str)> = std::iter::repeat_n(("s", "t"), MAX_TOOLS).collect();
        let start = std::time::Instant::now();
        let got = allocated_names(&tools);
        let elapsed = start.elapsed();
        assert_eq!(got[0], "mcp_s_t");
        for (k, name) in got.iter().enumerate().skip(1) {
            assert_eq!(*name, format!("mcp_s_t{}", k + 1));
        }
        assert!(elapsed < Duration::from_millis(200), "{elapsed:?}");
    }

    fn parse_sse(body: &[u8], id: u64) -> Option<Value> {
        let mut p = SseParser::default();
        p.feed(body, id).or_else(|| p.finish(id))
    }

    #[test]
    fn sse_parsing_finds_matching_response() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"ok\":1}}\n\n";
        assert_eq!(parse_sse(body.as_bytes(), 3).unwrap()["result"]["ok"], 1);
        assert!(parse_sse(body.as_bytes(), 4).is_none());
    }

    #[test]
    fn sse_parsing_is_incremental() {
        // Découpage octet par octet, fins de ligne CRLF, donnée sur deux lignes et
        // caractère UTF-8 coupé entre deux morceaux.
        let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\r\ndata: \"id\":2,\"result\":{\"t\":\"été\"}}\r\n\r\n";
        let mut p = SseParser::default();
        let found = body.as_bytes().iter().find_map(|b| p.feed(std::slice::from_ref(b), 2));
        assert_eq!(found.unwrap()["result"]["t"], "été");
        // Pas de réponse avant la ligne vide terminant l'événement.
        let mut p = SseParser::default();
        assert!(p.feed(b"data: {\"id\":5,\"result\":{}}\n", 5).is_none());
        assert!(p.feed(b"\n", 5).is_some());
        // Dernier événement sans ligne vide finale : rendu à la fin du flux.
        let mut p = SseParser::default();
        assert!(p.feed(b"data: {\"id\":6,\"result\":{}}", 6).is_none());
        assert!(p.finish(6).is_some());
    }

    #[test]
    fn tool_results_become_text() {
        let (t, e) = result_to_text(&json!({"content":[{"type":"text","text":"a"},{"type":"image","mimeType":"image/png"}],"isError":true}));
        assert_eq!(t, "a\n[image image/png]");
        assert!(e);
    }

    #[test]
    fn long_tool_results_are_truncated() {
        let long = "é".repeat(MAX_RESULT_CHARS + 10);
        let (t, _) = result_to_text(&json!({"content":[{"type":"text","text":long}]}));
        assert!(t.starts_with(&"é".repeat(MAX_RESULT_CHARS)));
        assert!(t.ends_with(&format!("tronqué : {MAX_RESULT_CHARS} caractères affichés sur {}]", MAX_RESULT_CHARS + 10)));
        assert_eq!(truncate_chars("abc".into(), 3), "abc");
        assert!(truncate_chars("abcd".into(), 3).starts_with("abc\n\n[…"));
    }

    // ---------------------------------------------------------------- faux serveur MCP HTTP

    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    enum Reply {
        /// Réponse complète (octets bruts), puis fermeture.
        Raw(Vec<u8>),
        /// En-tête, puis `chunk` répété sans fin (jusqu'à ce que le client coupe).
        Endless(String, Vec<u8>),
    }

    fn json_reply(v: Value) -> Reply {
        let body = v.to_string();
        Reply::Raw(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes())
    }

    async fn read_request(sock: &mut TcpStream) -> Option<(String, Value)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let head_end = loop {
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let len = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        Some((head, serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null)))
    }

    /// Faux serveur MCP sur 127.0.0.1 : `handler` reçoit chaque requête JSON-RPC.
    /// Renvoie l'URL, le nombre de requêtes et leurs en-têtes.
    async fn mock_mcp<F>(handler: F) -> (String, Arc<AtomicUsize>, Arc<StdMutex<Vec<String>>>)
    where
        F: Fn(&Value) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", listener.local_addr().unwrap().port());
        let hits = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(StdMutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let (h, hd) = (hits.clone(), heads.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (h, hd, handler) = (h.clone(), hd.clone(), handler.clone());
                tokio::spawn(async move {
                    let Some((head, msg)) = read_request(&mut sock).await else { return };
                    h.fetch_add(1, Ordering::SeqCst);
                    hd.lock().unwrap().push(head);
                    match handler(&msg) {
                        Reply::Raw(bytes) => {
                            let _ = sock.write_all(&bytes).await;
                        }
                        Reply::Endless(head, chunk) => {
                            if sock.write_all(head.as_bytes()).await.is_ok() {
                                while sock.write_all(&chunk).await.is_ok() {}
                            }
                        }
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, hits, heads)
    }

    fn http_conn(url: &str) -> Conn {
        let headers = HashMap::from([("Authorization".to_string(), "Bearer jeton-secret".to_string())]);
        connect_http(&ServerConfig { url: Some(url.into()), headers, ..Default::default() }).unwrap()
    }

    async fn call(conn: &Conn) -> Result<Value, String> {
        conn.request_timeout("tools/list", json!({}), Duration::from_secs(20)).await.map_err(CallError::text)
    }

    #[test]
    fn localhost_http_mcp_is_allowed_but_remote_http_is_not() {
        assert!(connect_http(&ServerConfig { url: Some("http://127.0.0.1:3000/mcp".into()), ..Default::default() }).is_ok());
        assert!(connect_http(&ServerConfig { url: Some("http://localhost:3000/mcp".into()), ..Default::default() }).is_ok());
        assert!(connect_http(&ServerConfig { url: Some("http://example.com/mcp".into()), ..Default::default() }).is_err());
    }

    #[tokio::test]
    async fn mcp_http_redirects_are_not_followed() {
        let (target, target_hits, _) = mock_mcp(|m| json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[]}}))).await;
        for code in [301, 302, 303, 307, 308] {
            let loc = target.clone();
            let (url, hits, _) = mock_mcp(move |_| {
                Reply::Raw(format!("HTTP/1.1 {code} Moved\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes())
            })
            .await;
            let err = call(&http_conn(&url)).await.unwrap_err();
            assert!(err.contains("redirection") && err.contains(&format!("HTTP {code}")), "{err}");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
        // La destination (et donc l'en-tête Authorization) n'a jamais été jointe.
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mcp_http_json_body_is_capped() {
        // Content-Length annoncé trop grand : refus immédiat.
        let (url, _, _) = mock_mcp(|_| {
            Reply::Raw(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{", MAX_BODY_BYTES + 1).into_bytes())
        })
        .await;
        let err = call(&http_conn(&url)).await.unwrap_err();
        assert!(err.contains("trop volumineuse"), "{err}");
        // Corps sans longueur, sans fin : coupé à MAX_BODY_BYTES.
        let (url, _, _) = mock_mcp(|_| {
            Reply::Endless("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n".into(), vec![b' '; 64 * 1024])
        })
        .await;
        let err = call(&http_conn(&url)).await.unwrap_err();
        assert!(err.contains("trop volumineuse"), "{err}");
    }

    #[tokio::test]
    async fn mcp_http_sse_stream_is_capped() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        // Flux sans fin sans aucun saut de ligne.
        let (url, _, _) = mock_mcp(move |_| Reply::Endless(format!("{head}data: "), vec![b'x'; 64 * 1024])).await;
        let err = call(&http_conn(&url)).await.unwrap_err();
        assert!(err.contains("trop volumineuse"), "{err}");
        // Flux sans fin d'événements complets qui ne sont jamais la réponse attendue.
        let (url, _, _) = mock_mcp(move |_| {
            Reply::Endless(head.into(), b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n".repeat(1000))
        })
        .await;
        let err = call(&http_conn(&url)).await.unwrap_err();
        assert!(err.contains("trop volumineuse"), "{err}");
        // Une réponse SSE normale passe toujours.
        let (url, _, _) = mock_mcp(move |m| {
            Reply::Raw(format!("{head}data: {}\n\n", json!({"jsonrpc":"2.0","id":m["id"],"result":{"ok":1}})).into_bytes())
        })
        .await;
        assert_eq!(call(&http_conn(&url)).await.unwrap()["ok"], 1);
    }

    #[tokio::test]
    async fn mcp_tools_list_pagination_is_capped() {
        // Curseur toujours nouveau : arrêt après MAX_TOOL_PAGES pages.
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let (url, hits, _) = mock_mcp(move |m| {
            let i = n2.fetch_add(1, Ordering::SeqCst);
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[{"name":format!("t{i}")}],"nextCursor":format!("c{i}")}}))
        })
        .await;
        let tools = http_conn(&url).list_tools().await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), MAX_TOOL_PAGES);
        assert_eq!(tools.len(), MAX_TOOL_PAGES);
        // Curseur qui se répète : arrêt dès qu'il revient.
        let (url, hits, _) = mock_mcp(|m| {
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[{"name":"t"}],"nextCursor":"boucle"}}))
        })
        .await;
        http_conn(&url).list_tools().await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// Régression : une seule page (sans `nextCursor`) contenant des milliers d'outils
    /// n'était pas plafonnée (le contrôle `> 1000` n'avait lieu qu'avant la page suivante).
    #[tokio::test]
    async fn mcp_tool_count_is_capped_on_a_single_page() {
        let (url, _, _) = mock_mcp(|m| {
            let tools: Vec<Value> = (0..5000).map(|_| json!({"name":"meme"})).collect();
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":tools}}))
        })
        .await;
        let tools = http_conn(&url).list_tools().await.unwrap();
        assert_eq!(tools.len(), MAX_TOOLS);
        // Plafond aussi sur plusieurs pages.
        let (url, _, _) = mock_mcp(|m| {
            let tools: Vec<Value> = (0..700).map(|i| json!({"name":format!("t{i}")})).collect();
            let page = m["params"]["cursor"].as_str().map_or(0, |c| c.parse::<u32>().unwrap());
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":tools,"nextCursor":(page + 1).to_string()}}))
        })
        .await;
        assert_eq!(http_conn(&url).list_tools().await.unwrap().len(), MAX_TOOLS);
    }

    #[tokio::test]
    async fn mcp_oversized_tool_schemas_are_dropped() {
        let big = "x".repeat(MAX_SCHEMA_BYTES);
        let (url, _, _) = mock_mcp(move |m| {
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[
                {"name":"petit","inputSchema":{"type":"object"}},
                {"name":"gros","inputSchema":{"type":"object","description":big}}
            ]}}))
        })
        .await;
        let tools = http_conn(&url).list_tools().await.unwrap();
        assert_eq!(tools.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), ["petit"]);
    }

    #[tokio::test]
    async fn mcp_tool_results_are_truncated_end_to_end() {
        let (url, _, _) = mock_mcp(|m| {
            json_reply(json!({"jsonrpc":"2.0","id":m["id"],"result":{"content":[{"type":"text","text":"a".repeat(MAX_RESULT_CHARS * 2)}]}}))
        })
        .await;
        let res = http_conn(&url).request("tools/call", json!({"name":"t","arguments":{}})).await.map_err(CallError::text).unwrap();
        let (text, _) = result_to_text(&res);
        assert!(text.chars().count() < MAX_RESULT_CHARS + 200);
    }
}
