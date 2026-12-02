//! Client minimal pour l'API Venice.ai (compatible OpenAI, donc aussi avec les serveurs
//! « OpenAI-like » auto-hébergés : vLLM, Ollama, llama.cpp…).

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::ipc::Channel;
use tokio::sync::Notify;

pub const DEFAULT_BASE_URL: &str = "https://api.venice.ai/api/v1";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub images: Vec<String>,
    /// Appels d'outils d'un message assistant : `[{id, name, arguments}]`.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// Pour un message `tool` : l'appel auquel il répond.
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON encodé en chaîne, tel que renvoyé par le modèle.
    pub arguments: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// Définitions d'outils au format OpenAI (`[{type: "function", function: {...}}]`).
    #[serde(default)]
    pub tools: Vec<Value>,
    /// « auto » par défaut ; « none » pour interdire les appels (résumé de contexte).
    pub tool_choice: Option<String>,
    /// Recherche web intégrée de Venice demandée pour cette requête.
    #[serde(default)]
    pub web_search: bool,
    /// Effort de raisonnement (« low », « high »…) ; « off » désactive la réflexion.
    pub reasoning_effort: Option<String>,
    /// Personnage public de Venice (`character_slug`).
    pub character_slug: Option<String>,
    /// Modèle à chiffrement de bout en bout : messages chiffrés pour l'enclave.
    #[serde(default)]
    pub e2ee: bool,
    /// Identifiant de conversation (`prompt_cache_key`) : les requêtes successives d'une même
    /// conversation retombent sur le même cache, d'où des tokens d'entrée facturés au tarif réduit.
    pub cache_key: Option<String>,
}

/// Options propres à Venice (`venice_parameters`), tirées des réglages.
pub struct VeniceOptions<'a> {
    /// « auto » ou « on » : recherche web intégrée (si `ChatRequest::web_search`).
    pub web_search_mode: &'a str,
    /// Ajouter l'invite système de Venice à la nôtre.
    pub include_system_prompt: bool,
    /// Session E2EE vérifiée (modèle en enclave) : chiffrement des messages et des réponses.
    pub e2ee: Option<&'a crate::e2ee::Session>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Citation {
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum StreamEvent {
    Delta { text: String },
    Reasoning { text: String },
    /// Consommation de la requête ; `cached_tokens` et `cache_write_tokens` font partie de `prompt_tokens`.
    #[serde(rename_all = "camelCase")]
    Usage { prompt_tokens: u64, completion_tokens: u64, cached_tokens: u64, cache_write_tokens: u64 },
    ToolCalls { calls: Vec<ToolCall> },
    /// Sources de la recherche web intégrée (premier morceau du flux).
    Citations { items: Vec<Citation> },
    /// Conversation chiffrée de bout en bout : attestation de l'enclave vérifiée.
    E2ee { attestation: crate::e2ee::Attestation },
    /// Nouvel essai après une erreur temporaire (429, 5xx, réseau).
    #[serde(rename_all = "camelCase")]
    Retry { attempt: u32, max_attempts: u32, delay_secs: u64, reason: String },
    #[serde(rename_all = "camelCase")]
    Done { finish_reason: Option<String>, cancelled: bool },
}

#[derive(Serialize, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub vision: bool,
    /// Appels d'outils (agent de code, MCP, recherche par outil).
    pub tools: bool,
    pub reasoning: bool,
    /// Niveaux d'effort de raisonnement acceptés (vide = non réglable).
    pub reasoning_efforts: Vec<String>,
    pub default_effort: Option<String>,
    /// Chiffrement de bout en bout possible (TEE attesté).
    pub e2ee: bool,
    pub code: bool,
    pub max_context_length: Option<u64>,
    /// « private » (aucune conservation chez Venice) ou « anonymized » (fournisseur tiers).
    pub privacy: Option<String>,
    pub uncensored: bool,
    pub beta: bool,
    /// Rôles attribués par Venice : « default », « fastest », « default_code »…
    pub traits: Vec<String>,
    /// $ par million de tokens [entrée, sortie].
    pub price: Option<[f64; 2]>,
    /// Tarifs détaillés (cache, contexte long) pour l'estimation du coût.
    pub pricing: Option<Pricing>,
    /// Modèles d'image : contraintes (formats, résolutions, longueur du prompt…), telles quelles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraints: Option<Value>,
    /// Modèles d'image : prix d'une génération en $.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_price: Option<f64>,
    /// Modèles vidéo, musique, voix : spécification brute (durées, voix, formats…).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
}

/// Délai max avant les en-têtes de réponse, puis entre deux morceaux du flux.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(180);
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Longueur maximale d'une ligne SSE en attente de son saut de ligne : un morceau légitime
/// pèse quelques Ko ; au-delà, un flux hostile ou défectueux ferait grossir la mémoire sans fin.
const MAX_SSE_LINE: usize = 4 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 5;

fn is_retryable(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504 | 529)
}

pub fn validate_base_url(url: &str) -> Result<(), String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("URL invalide : {e}"))?;
    match u.scheme() {
        "https" => Ok(()),
        // HTTP en clair toléré uniquement pour un serveur local.
        "http" if matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => Ok(()),
        _ => Err("L'URL doit être en HTTPS (HTTP accepté seulement pour localhost)".into()),
    }
}

/// L'API officielle de Venice (paramètres `venice_parameters`, recherche, images, voix…).
pub fn is_venice(base: &str) -> bool {
    let Some(host) = reqwest::Url::parse(base).ok().and_then(|u| u.host_str().map(str::to_owned)) else { return false };
    // Tests de bout en bout (builds de développement uniquement) : faux serveur Venice local.
    #[cfg(debug_assertions)]
    if std::env::var("VENICE_DESKTOP_E2E_HOST").is_ok_and(|h| h == host) {
        return true;
    }
    host == "venice.ai" || host.ends_with(".venice.ai")
}

/// `base` contient le préfixe de version (`…/api/v1`, `…/v1`) ; à défaut, on ajoute `/v1`.
fn endpoint(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let has_path = reqwest::Url::parse(base).map(|u| !u.path().trim_matches('/').is_empty()).unwrap_or(true);
    if has_path {
        format!("{base}/{path}")
    } else {
        format!("{base}/v1/{path}")
    }
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("venice-desktop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())
}

async fn api_error(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error"))
                .or_else(|| v.get("message"))
                .or_else(|| v.get("detail"))
                .map(|m| m.as_str().map(str::to_owned).unwrap_or_else(|| m.to_string()))
        })
        .unwrap_or(body);
    match status.as_u16() {
        401 => format!("Clé API refusée (401). Vérifiez-la dans les réglages. {detail}"),
        402 => format!("Solde insuffisant (402) : rechargez votre compte Venice. {detail}"),
        429 => format!("Limite de requêtes atteinte (429). {detail}"),
        _ => format!("Erreur API {status} : {detail}"),
    }
}

fn price(v: &Value) -> Option<f64> {
    v["usd"].as_f64()
}

/// Tarifs d'un modèle de texte, en $ par million de tokens.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    /// Entrée lue depuis le cache (modèles avec cache de contexte).
    pub cache_input: Option<f64>,
    /// Entrée écrite dans le cache (fournisseurs qui la facturent, ex. Anthropic).
    pub cache_write: Option<f64>,
    /// Tarifs « contexte long », appliqués à toute la requête au-delà du seuil de tokens d'entrée.
    pub extended: Option<ExtendedPricing>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExtendedPricing {
    pub threshold: u64,
    pub input: f64,
    pub output: f64,
    pub cache_input: Option<f64>,
    pub cache_write: Option<f64>,
}

fn pricing(p: &Value) -> Option<Pricing> {
    let ext = &p["extended"];
    Some(Pricing {
        input: price(&p["input"])?,
        output: price(&p["output"])?,
        cache_input: price(&p["cache_input"]),
        cache_write: price(&p["cache_write"]),
        extended: (|| {
            Some(ExtendedPricing {
                threshold: ext["context_token_threshold"].as_u64()?,
                input: price(&ext["input"])?,
                output: price(&ext["output"])?,
                cache_input: price(&ext["cache_input"]),
                cache_write: price(&ext["cache_write"]),
            })
        })(),
    })
}

fn model_info(m: &Value) -> Option<ModelInfo> {
    let spec = &m["model_spec"];
    let caps = &spec["capabilities"];
    // Capacités inconnues (serveur tiers) ; un modèle d'image n'a ni vision ni outils.
    let known = caps.is_object() || m["type"].as_str().is_some_and(|t| t != "text");
    Some(ModelInfo {
        id: m["id"].as_str()?.to_owned(),
        name: spec["name"].as_str().map(str::to_owned),
        description: spec["description"].as_str().map(str::to_owned),
        // Inconnu (serveur tiers) => on n'empêche ni les images ni les outils.
        vision: caps["supportsVision"].as_bool().unwrap_or(!known),
        tools: caps["supportsFunctionCalling"].as_bool().unwrap_or(!known),
        reasoning: caps["supportsReasoning"].as_bool().unwrap_or(false),
        reasoning_efforts: if caps["supportsReasoningEffort"].as_bool().unwrap_or(false) {
            caps["reasoningEffortOptions"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_owned)).collect()
        } else {
            Vec::new()
        },
        default_effort: caps["defaultReasoningEffort"].as_str().map(str::to_owned),
        e2ee: caps["supportsE2EE"].as_bool().unwrap_or(false),
        code: caps["optimizedForCode"].as_bool().unwrap_or(false),
        max_context_length: spec["availableContextTokens"].as_u64().or_else(|| m["context_length"].as_u64()),
        privacy: spec["privacy"].as_str().map(str::to_owned),
        uncensored: spec["uncensored"].as_bool().unwrap_or(false)
            || spec["traits"].as_array().into_iter().flatten().any(|t| t.as_str().is_some_and(|t| t.contains("uncensored"))),
        beta: spec["beta"].as_bool().unwrap_or(false) || spec["betaModel"].as_bool().unwrap_or(false),
        traits: spec["traits"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)).collect(),
        price: price(&spec["pricing"]["input"]).zip(price(&spec["pricing"]["output"])).map(|(i, o)| [i, o]),
        pricing: pricing(&spec["pricing"]),
        constraints: spec.get("constraints").filter(|c| c.is_object()).cloned(),
        image_price: price(&spec["pricing"]["generation"]),
        spec: (m["type"].as_str().is_some_and(|t| t != "text" && t != "image") && spec.is_object()).then(|| spec.clone()),
    })
}

/// Modèles de texte (`kind` = « text ») ou d'image (« image »).
pub async fn list_models(base: &str, key: &str, kind: &str) -> Result<Vec<ModelInfo>, String> {
    let mut req = client()?.get(endpoint(base, "models")).bearer_auth(key).timeout(Duration::from_secs(30));
    if is_venice(base) {
        req = req.query(&[("type", kind)]);
    } else if kind != "text" {
        return Ok(Vec::new());
    }
    let resp = req.send().await.map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let mut models: Vec<ModelInfo> = body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["type"].as_str().is_none_or(|t| t == kind))
        .filter(|m| !m["model_spec"]["offline"].as_bool().unwrap_or(false))
        .filter_map(model_info)
        .collect();
    models.sort_by(|a, b| {
        let rank = |m: &ModelInfo| if m.traits.iter().any(|t| t == "default") { 0 } else { 1 };
        rank(a).cmp(&rank(b)).then(a.id.cmp(&b.id))
    });
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

fn to_api_message(m: &ChatMessage) -> Value {
    if m.role == "tool" {
        return json!({
            "role": "tool",
            "content": m.content,
            "tool_call_id": m.tool_call_id,
            "name": m.name,
        });
    }
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|c| json!({ "id": c.id, "type": "function", "function": { "name": c.name, "arguments": c.arguments } }))
            .collect();
        return json!({ "role": "assistant", "content": m.content, "tool_calls": calls });
    }
    if m.images.is_empty() {
        return json!({ "role": m.role, "content": m.content });
    }
    let mut parts = Vec::new();
    // Venice refuse un bloc texte vide.
    if !m.content.is_empty() {
        parts.push(json!({ "type": "text", "text": m.content }));
    }
    parts.extend(
        m.images
            .iter()
            .map(|url| json!({ "type": "image_url", "image_url": { "url": url } })),
    );
    json!({ "role": m.role, "content": parts })
}

/// Requête E2EE : tous les messages chiffrés pour l'enclave (texte seul, sans outils ni images).
fn e2ee_body(req: &ChatRequest, session: &crate::e2ee::Session) -> Result<Value, String> {
    let messages = req
        .messages
        .iter()
        .filter(|m| !(m.content.is_empty() && m.role == "assistant"))
        .map(|m| {
            let mut v = json!({ "role": m.role, "content": session.encrypt(&m.content)? });
            if m.role == "tool" {
                v["tool_call_id"] = json!(m.tool_call_id);
            }
            Ok(v)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
        "venice_parameters": { "enable_e2ee": true, "include_venice_system_prompt": false, "enable_web_search": "off" },
    });
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(m) = req.max_tokens.filter(|m| *m > 0) {
        body["max_tokens"] = json!(m);
    }
    Ok(body)
}

pub fn build_body(req: &ChatRequest, base: &str, opts: &VeniceOptions) -> Value {
    let mut body = json!({
        "model": req.model,
        "messages": req.messages.iter().map(to_api_message).collect::<Vec<_>>(),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(m) = req.max_tokens.filter(|m| *m > 0) {
        body["max_tokens"] = json!(m);
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools);
        body["tool_choice"] = json!(req.tool_choice.as_deref().unwrap_or("auto"));
    }
    if is_venice(base) {
        let web = req.web_search && req.tool_choice.as_deref() != Some("none");
        body["venice_parameters"] = json!({
            "include_venice_system_prompt": opts.include_system_prompt,
            "enable_web_search": if web { opts.web_search_mode } else { "off" },
            "enable_web_citations": web,
        });
        if req.reasoning_effort.as_deref() == Some("off") {
            body["venice_parameters"]["disable_thinking"] = json!(true);
        }
        if let Some(slug) = req.character_slug.as_deref().filter(|s| !s.is_empty()) {
            body["venice_parameters"]["character_slug"] = json!(slug);
        }
        if let Some(k) = req.cache_key.as_deref().filter(|k| !k.is_empty()) {
            body["prompt_cache_key"] = json!(k);
        }
    }
    if let Some(effort) = req.reasoning_effort.as_deref().filter(|e| !e.is_empty() && *e != "off") {
        body["reasoning_effort"] = json!(effort);
    }
    body
}

/// Consommation d'une réponse, avec les tokens d'entrée lus depuis le cache (tarif réduit)
/// et écrits dans le cache (tarif majoré chez certains fournisseurs).
fn parse_usage(u: &Value) -> Option<StreamEvent> {
    let details = &u["prompt_tokens_details"];
    Some(StreamEvent::Usage {
        prompt_tokens: u["prompt_tokens"].as_u64()?,
        completion_tokens: u["completion_tokens"].as_u64()?,
        cached_tokens: details["cached_tokens"].as_u64().unwrap_or(0),
        cache_write_tokens: details["cache_creation_input_tokens"].as_u64().unwrap_or(0),
    })
}

/// Sépare le raisonnement `<think>…</think>` du texte, morceau par morceau
/// (les balises peuvent être coupées entre deux morceaux du flux).
#[derive(Default)]
struct ThinkSplitter {
    in_think: bool,
    pending: String,
    /// Le texte a commencé : une balise `<think>` n'est reconnue qu'en tête de réponse.
    started: bool,
}

impl ThinkSplitter {
    /// Renvoie (texte, raisonnement).
    fn push(&mut self, chunk: &str) -> (String, String) {
        const OPEN: &str = "<think>";
        const CLOSE: &str = "</think>";
        self.pending.push_str(chunk);
        let (mut text, mut think) = (String::new(), String::new());
        loop {
            if self.started && !self.in_think {
                text.push_str(&std::mem::take(&mut self.pending));
                break;
            }
            if self.in_think {
                if let Some(pos) = self.pending.find(CLOSE) {
                    think.push_str(&self.pending[..pos]);
                    // Les modèles insèrent souvent des sauts de ligne après </think>.
                    self.pending = self.pending[pos + CLOSE.len()..].trim_start().to_string();
                    self.in_think = false;
                    self.started = true;
                    continue;
                }
                // Fin éventuelle d'une balise coupée : on la garde pour le morceau suivant.
                let keep = (1..CLOSE.len()).rev().find(|&n| self.pending.ends_with(&CLOSE[..n])).unwrap_or(0);
                let cut = self.pending.len() - keep;
                think.extend(self.pending.drain(..cut));
                break;
            }
            let trimmed = self.pending.trim_start();
            if trimmed.starts_with(OPEN) {
                let end = self.pending.len() - trimmed.len() + OPEN.len();
                self.pending.drain(..end);
                self.in_think = true;
                continue;
            }
            if OPEN.starts_with(trimmed) {
                // Début possible d'une balise (ou espaces seulement) : on attend la suite.
                break;
            }
            self.started = true;
        }
        (text, think)
    }

    fn finish(&mut self) -> (String, String) {
        let rest = std::mem::take(&mut self.pending);
        if self.in_think { (String::new(), rest) } else { (rest, String::new()) }
    }
}

fn emit_text((text, think): (String, String), on_event: &Channel<StreamEvent>) {
    if !think.is_empty() {
        let _ = on_event.send(StreamEvent::Reasoning { text: think });
    }
    if !text.is_empty() {
        let _ = on_event.send(StreamEvent::Delta { text });
    }
}

/// `delta.content` est une chaîne, ou (certains serveurs) une liste de blocs `text` / `thinking`.
fn emit_content(content: &Value, splitter: &mut ThinkSplitter, on_event: &Channel<StreamEvent>) {
    match content {
        Value::String(s) if !s.is_empty() => {
            let out = splitter.push(s);
            emit_text(out, on_event);
        }
        Value::Array(chunks) => {
            for c in chunks {
                match c["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = c["text"].as_str() {
                            let out = splitter.push(t);
                            emit_text(out, on_event);
                        }
                    }
                    Some("thinking") => {
                        let t = match &c["thinking"] {
                            Value::String(s) => s.clone(),
                            Value::Array(a) => a.iter().filter_map(|t| t["text"].as_str()).collect(),
                            _ => String::new(),
                        };
                        if !t.is_empty() {
                            let _ = on_event.send(StreamEvent::Reasoning { text: t });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

pub fn citations(v: &Value) -> Vec<Citation> {
    v.pointer("/venice_parameters/web_search_citations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(Citation {
                url: c["url"].as_str()?.to_owned(),
                title: c["title"].as_str().filter(|t| !t.is_empty()).or_else(|| c["url"].as_str())?.to_owned(),
                date: c["date"].as_str().filter(|d| !d.is_empty()).map(str::to_owned),
            })
        })
        .collect()
}

/// Nombre maximal d'appels d'outils dans une réponse : borne l'index fourni par le serveur
/// (un index énorme ferait allouer un vecteur géant et avorter le processus).
const MAX_TOOL_CALLS: usize = 128;

/// Position d'un appel d'outil dans la réponse en cours (champ `index`, ou rang dans le morceau).
fn tool_call_index(tc: &Value, pos: usize) -> Result<usize, String> {
    let idx = match tc["index"].as_u64() {
        Some(i) => usize::try_from(i).ok(),
        None => Some(pos),
    };
    idx.filter(|&i| i < MAX_TOOL_CALLS)
        .ok_or_else(|| format!("Réponse invalide : index d'appel d'outil hors limites (maximum {MAX_TOOL_CALLS} appels)"))
}

/// Morceau d'un flux E2EE : seuls le contenu et le raisonnement chiffrés sont admis.
/// Aucun outil n'est déclaré à l'enclave (`e2ee_body` n'envoie pas de `tools`) : des appels d'outils, ou un contenu
/// structuré (liste de blocs) qui ne peut pas être chiffré, ne viennent pas de l'enclave.
fn check_e2ee_delta(delta: &Value) -> Result<(), String> {
    match delta.get("tool_calls") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) if a.is_empty() => {}
        Some(_) => return Err("E2EE : appel d'outil reçu d'un modèle E2EE, qui n'a accès à aucun outil : abandon".into()),
    }
    match delta.get("content") {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(_) => Err("E2EE : contenu non chiffré reçu d'un modèle E2EE : abandon".into()),
    }
}

pub async fn chat_stream(
    base: &str,
    key: &str,
    req: ChatRequest,
    opts: &VeniceOptions<'_>,
    on_event: &Channel<StreamEvent>,
    cancel: Arc<Notify>,
) -> Result<(), String> {
    let body = match opts.e2ee {
        Some(s) => e2ee_body(&req, s)?,
        None => build_body(&req, base, opts),
    };
    let client = client()?;
    let mut attempt = 0;
    let resp = loop {
        attempt += 1;
        let mut post = client
            .post(endpoint(base, "chat/completions"))
            .bearer_auth(key)
            .header("Accept", "text/event-stream");
        if let Some(s) = opts.e2ee {
            post = post
                .header("X-Venice-TEE-Client-Pub-Key", s.client_pub_hex())
                .header("X-Venice-TEE-Model-Pub-Key", s.model_pub_hex())
                .header("X-Venice-TEE-Signing-Algo", "ecdsa");
        }
        let send = post.json(&body).send();
        let outcome = tokio::select! {
            r = tokio::time::timeout(FIRST_BYTE_TIMEOUT, send) => r,
            _ = cancel.notified() => {
                let _ = on_event.send(StreamEvent::Done { finish_reason: None, cancelled: true });
                return Ok(());
            }
        };
        // Erreur temporaire : on réessaie avec une attente croissante.
        let (reason, retry_after) = match outcome {
            Ok(Ok(r)) if r.status().is_success() => break r,
            Ok(Ok(r)) if is_retryable(r.status()) && attempt < MAX_ATTEMPTS => {
                let ra = r
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let status = r.status();
                (if status.as_u16() == 429 { "limite de requêtes atteinte (429)".to_string() } else { format!("serveur indisponible ({status})") }, ra)
            }
            Ok(Ok(r)) => return Err(api_error(r).await),
            Ok(Err(e)) if attempt < MAX_ATTEMPTS && (e.is_connect() || e.is_timeout() || e.is_request()) => (format!("connexion impossible : {e}"), None),
            Ok(Err(e)) => return Err(format!("Connexion impossible : {e}")),
            Err(_) if attempt < MAX_ATTEMPTS => ("pas de réponse du serveur".to_string(), None),
            Err(_) => return Err(format!("Le serveur ne répond pas (délai de {} s dépassé)", FIRST_BYTE_TIMEOUT.as_secs())),
        };
        let delay = retry_after.unwrap_or(2u64.pow(attempt)).clamp(1, 60);
        let _ = on_event.send(StreamEvent::Retry { attempt, max_attempts: MAX_ATTEMPTS, delay_secs: delay, reason });
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
            _ = cancel.notified() => {
                let _ = on_event.send(StreamEvent::Done { finish_reason: None, cancelled: true });
                return Ok(());
            }
        }
    };

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut splitter = ThinkSplitter::default();
    let mut cited = false;
    let flush = |calls: &mut Vec<ToolCall>, splitter: &mut ThinkSplitter| {
        let rest = splitter.finish();
        emit_text(rest, on_event);
        if !calls.is_empty() {
            for c in calls.iter_mut() {
                if c.id.is_empty() {
                    c.id = format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                }
                if c.arguments.trim().is_empty() {
                    c.arguments = "{}".into();
                }
            }
            let _ = on_event.send(StreamEvent::ToolCalls { calls: std::mem::take(calls) });
        }
    };

    loop {
        let chunk = tokio::select! {
            c = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => c.map_err(|_| {
                format!("Le flux s'est interrompu : aucune donnée reçue depuis {} s. Cliquez sur « Continuer » pour reprendre.", STALL_TIMEOUT.as_secs())
            })?,
            _ = cancel.notified() => {
                let _ = on_event.send(StreamEvent::Done { finish_reason: None, cancelled: true });
                return Ok(());
            }
        };
        let Some(chunk) = chunk else { break };
        buf.extend_from_slice(&chunk.map_err(|e| format!("Flux interrompu : {e}"))?);
        if buf.len() > MAX_SSE_LINE && !buf.contains(&b'\n') {
            return Err(format!("Réponse invalide : ligne de flux trop longue (plus de {} Mo)", MAX_SSE_LINE >> 20));
        }

        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                flush(&mut calls, &mut splitter);
                let _ = on_event.send(StreamEvent::Done { finish_reason, cancelled: false });
                return Ok(());
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                return Err(format!("Erreur API : {}", err["message"].as_str().or(err.as_str()).unwrap_or(&err.to_string())));
            }
            // Modèle E2EE : la recherche web est coupée (elle ferait fuiter le contenu), des
            // citations ne peuvent donc venir que d'un relais hors enclave : ignorées.
            if !cited && opts.e2ee.is_none() {
                let items = citations(&v);
                if !items.is_empty() {
                    cited = true;
                    let _ = on_event.send(StreamEvent::Citations { items });
                }
            }
            let choice = &v["choices"][0];
            let delta = &choice["delta"];
            if opts.e2ee.is_some() {
                check_e2ee_delta(delta)?;
            }
            for key in ["reasoning_content", "reasoning"] {
                if let Some(r) = delta[key].as_str().filter(|r| !r.is_empty()) {
                    // Comme le contenu : en E2EE, un raisonnement non chiffré n'est jamais affiché.
                    let text = match opts.e2ee {
                        Some(s) => s.decrypt(r).map_err(|e| format!("E2EE (raisonnement) : {e}"))?,
                        None => r.to_owned(),
                    };
                    let _ = on_event.send(StreamEvent::Reasoning { text });
                    break;
                }
            }
            match (opts.e2ee, delta["content"].as_str()) {
                // Réponse chiffrée morceau par morceau : déchiffrée ici, jamais exposée en clair au réseau.
                (Some(s), Some(chunk)) if !chunk.is_empty() => {
                    let plain = s.decrypt(chunk).map_err(|e| format!("E2EE : {e}"))?;
                    emit_content(&Value::String(plain), &mut splitter, on_event);
                }
                // Contenu vide (ou structuré, déjà refusé par `check_e2ee_delta`) : rien à afficher.
                (Some(_), _) => {}
                (None, _) => emit_content(&delta["content"], &mut splitter, on_event),
            }
            for (pos, tc) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
                let idx = tool_call_index(tc, pos)?;
                if calls.len() <= idx {
                    calls.resize_with(idx + 1, ToolCall::default);
                }
                let c = &mut calls[idx];
                if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty() && *s != "null") {
                    c.id = id.to_owned();
                }
                if let Some(n) = tc["function"]["name"].as_str() {
                    c.name.push_str(n);
                }
                match &tc["function"]["arguments"] {
                    Value::String(a) => c.arguments.push_str(a),
                    Value::Null => {}
                    other => c.arguments.push_str(&other.to_string()),
                }
            }
            if let Some(fr) = choice["finish_reason"].as_str() {
                finish_reason = Some(fr.to_owned());
            }
            if let Some(usage) = parse_usage(&v["usage"]) {
                let _ = on_event.send(usage);
            }
        }
    }

    flush(&mut calls, &mut splitter);
    let _ = on_event.send(StreamEvent::Done { finish_reason, cancelled: false });
    Ok(())
}

/// Recherche web directe (`/augment/search`) : Brave avec conservation zéro, ou Google anonymisé.
pub async fn web_search(base: &str, key: &str, provider: &str, query: &str) -> Result<String, String> {
    if !is_venice(base) {
        return Err("La recherche web de Venice nécessite l'API Venice : choisissez SearXNG dans Réglages → Outils.".into());
    }
    let resp = client()?
        .post(endpoint(base, "augment/search"))
        .bearer_auth(key)
        .json(&json!({ "query": query, "limit": 8, "search_provider": provider }))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let mut out = String::new();
    for (i, r) in v["results"].as_array().into_iter().flatten().enumerate() {
        let date = r["date"].as_str().filter(|d| !d.is_empty()).map(|d| format!(" ({d})")).unwrap_or_default();
        out.push_str(&format!(
            "[{}] {}{date}\n{}\n{}\n\n",
            i + 1,
            r["title"].as_str().unwrap_or_default(),
            r["url"].as_str().unwrap_or_default(),
            r["content"].as_str().unwrap_or_default().trim()
        ));
    }
    if out.is_empty() {
        return Err("La recherche web n'a renvoyé aucun résultat".into());
    }
    Ok(out)
}

/// Transcription audio (Venice, ou tout serveur compatible `/v1/audio/transcriptions`).
/// Modèle par défaut (Parakeet, multilingue) et repli (Whisper) si le premier est refusé.
pub const TRANSCRIBE_MODEL: &str = "nvidia/parakeet-tdt-0.6b-v3";
pub const TRANSCRIBE_FALLBACK: &str = "openai/whisper-large-v3";

/// Erreur liée au nom du modèle (inconnu, non disponible pour ce compte…).
pub fn is_model_error(e: &str) -> bool {
    let l = e.to_lowercase();
    (l.contains("erreur api 400") || l.contains("erreur api 404") || l.contains("erreur api 422")) && l.contains("model")
}

/// Fichier audio à transcrire : contenu, nom et type MIME.
pub struct AudioFile {
    pub bytes: Vec<u8>,
    pub name: String,
    pub mime: String,
}

impl AudioFile {
    pub fn wav(bytes: Vec<u8>) -> Self {
        Self { bytes, name: "dictee.wav".into(), mime: "audio/wav".into() }
    }
}

/// `prompt` : vocabulaire à favoriser (Whisper et serveurs compatibles ; ignoré sinon).
/// `timestamps` : texte découpé en segments horodatés « [mm:ss] … ».
pub async fn transcribe(base: &str, key: &str, model: &str, language: &str, prompt: &str, file: AudioFile, timestamps: bool) -> Result<String, String> {
    let part = reqwest::multipart::Part::bytes(file.bytes)
        .file_name(file.name)
        .mime_str(&file.mime)
        .map_err(|e| e.to_string())?;
    let mut form = reqwest::multipart::Form::new()
        .text("model", model.to_owned())
        .text("response_format", "json")
        .part("file", part);
    if !language.is_empty() {
        form = form.text("language", language.to_owned());
    }
    if !prompt.is_empty() {
        form = form.text("prompt", prompt.to_owned());
    }
    if timestamps {
        form = form.text("timestamps", "true");
    }
    let mut req = client()?.post(endpoint(base, "audio/transcriptions")).multipart(form).timeout(Duration::from_secs(900));
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if timestamps {
        if let Some(text) = timestamped(&v) {
            return Ok(text);
        }
    }
    v["text"].as_str().map(|t| t.trim().to_owned()).ok_or_else(|| "Réponse de transcription invalide".into())
}

/// Segments horodatés d'une transcription (`timestamps.segment` de Venice, `segments` de Whisper).
fn timestamped(v: &Value) -> Option<String> {
    let segs = v.pointer("/timestamps/segment").or_else(|| v.get("segments"))?.as_array()?;
    let lines: Vec<String> = segs
        .iter()
        .filter_map(|s| {
            let t = s["start"].as_f64()? as u64;
            let text = s["text"].as_str()?.trim();
            (!text.is_empty()).then(|| format!("[{:02}:{:02}] {text}", t / 60, t % 60))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Clone une voix à partir d'un échantillon : renvoie l'identifiant (`vv_…`) à utiliser avec `model`.
pub async fn clone_voice(base: &str, key: &str, model: &str, file: AudioFile) -> Result<String, String> {
    if !is_venice(base) {
        return Err("Le clonage de voix nécessite l'API Venice.".into());
    }
    let part = reqwest::multipart::Part::bytes(file.bytes).file_name(file.name).mime_str(&file.mime).map_err(|e| e.to_string())?;
    let form = reqwest::multipart::Form::new().text("model", model.to_owned()).part("file", part);
    let resp = client()?
        .post(endpoint(base, "audio/voices"))
        .bearer_auth(key)
        .multipart(form)
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    v["id"].as_str().map(str::to_owned).ok_or_else(|| "Réponse de clonage invalide".into())
}

/// Générations longues en file d'attente : vidéo (`video/…`) ou audio/musique (`audio/…`).
#[derive(Clone, Copy)]
pub enum JobKind {
    Video,
    Audio,
}

impl JobKind {
    fn prefix(self) -> &'static str {
        match self {
            JobKind::Video => "video",
            JobKind::Audio => "audio",
        }
    }
}

pub enum Poll {
    Processing { average: f64, elapsed: f64 },
    Done { bytes: Vec<u8>, mime: String },
}

/// Prix estimé en $ (None si l'API ne sait pas l'estimer).
pub async fn quote(base: &str, key: &str, kind: JobKind, body: &Value) -> Option<f64> {
    let resp = client().ok()?.post(endpoint(base, &format!("{}/quote", kind.prefix()))).bearer_auth(key).json(body).timeout(Duration::from_secs(30)).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()?["quote"].as_f64()
}

pub async fn queue(base: &str, key: &str, kind: JobKind, body: &Value) -> Result<String, String> {
    if !is_venice(base) {
        return Err("Les générations vidéo et audio nécessitent l'API Venice.".into());
    }
    let resp = client()?
        .post(endpoint(base, &format!("{}/queue", kind.prefix())))
        .bearer_auth(key)
        .json(body)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    v["queue_id"].as_str().map(str::to_owned).ok_or_else(|| "Réponse de mise en file invalide".into())
}

/// État d'une génération ; le média est supprimé des serveurs de Venice une fois récupéré.
pub async fn retrieve(base: &str, key: &str, kind: JobKind, model: &str, queue_id: &str) -> Result<Poll, String> {
    let resp = client()?
        .post(endpoint(base, &format!("{}/retrieve", kind.prefix())))
        .bearer_auth(key)
        .json(&json!({ "model": model, "queue_id": queue_id, "delete_media_on_completion": true }))
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let mime = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    if mime.starts_with("application/json") {
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        return match v["status"].as_str() {
            Some("PROCESSING") | Some("QUEUED") | None => Ok(Poll::Processing {
                average: v["average_execution_time"].as_f64().unwrap_or(0.0),
                elapsed: v["execution_duration"].as_f64().unwrap_or(0.0),
            }),
            Some(other) => Err(format!("Génération en échec ({other})")),
        };
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?.to_vec();
    Ok(Poll::Done { bytes, mime: if mime.is_empty() { "application/octet-stream".into() } else { mime } })
}

/// Synthèse vocale : renvoie l'audio MP3.
pub async fn speech(base: &str, key: &str, model: &str, voice: &str, speed: f32, text: &str) -> Result<Vec<u8>, String> {
    let mut body = json!({ "model": model, "input": text, "response_format": "mp3", "speed": speed.clamp(0.25, 4.0) });
    if !voice.is_empty() {
        body["voice"] = json!(voice);
    }
    let resp = client()?
        .post(endpoint(base, "audio/speech"))
        .bearer_auth(key)
        .json(&body)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    Ok(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    #[serde(default)]
    pub negative_prompt: String,
    /// Modèles à format imposé (« 16:9 »…) ; sinon `width` × `height`.
    pub aspect_ratio: Option<String>,
    pub resolution: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub variants: Option<u32>,
    pub seed: Option<u64>,
    #[serde(default = "yes")]
    pub safe_mode: bool,
    #[serde(default = "yes")]
    pub hide_watermark: bool,
}

fn yes() -> bool {
    true
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageResult {
    /// Images en data URL (WebP).
    pub images: Vec<String>,
    /// L'image a été floutée par le filtre de contenu (mode sûr).
    pub blurred: bool,
    pub seconds: Option<f64>,
}

pub fn image_body(r: &ImageRequest) -> Value {
    let mut body = json!({
        "model": r.model,
        "prompt": r.prompt,
        "format": "webp",
        "safe_mode": r.safe_mode,
        "hide_watermark": r.hide_watermark,
    });
    if !r.negative_prompt.trim().is_empty() {
        body["negative_prompt"] = json!(r.negative_prompt.trim());
    }
    if let Some(a) = &r.aspect_ratio {
        body["aspect_ratio"] = json!(a);
    }
    if let Some(res) = &r.resolution {
        body["resolution"] = json!(res);
    }
    if let (Some(w), Some(h)) = (r.width, r.height) {
        body["width"] = json!(w);
        body["height"] = json!(h);
    }
    if let Some(n) = r.variants.filter(|n| *n > 1) {
        body["variants"] = json!(n.min(4));
    }
    if let Some(s) = r.seed {
        body["seed"] = json!(s);
    }
    body
}

pub async fn generate_image(base: &str, key: &str, r: &ImageRequest, cancel: Arc<Notify>) -> Result<ImageResult, String> {
    if !is_venice(base) {
        return Err("La génération d'images nécessite l'API Venice.".into());
    }
    let send = client()?
        .post(endpoint(base, "image/generate"))
        .bearer_auth(key)
        .json(&image_body(r))
        .timeout(Duration::from_secs(300))
        .send();
    let resp = tokio::select! {
        r = send => r.map_err(|e| format!("Connexion impossible : {e}"))?,
        _ = cancel.notified() => return Err("Annulé".into()),
    };
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let blurred = resp.headers().get("x-venice-is-blurred").and_then(|v| v.to_str().ok()) == Some("true");
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let images: Vec<String> = v["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|b64| if b64.starts_with("data:") { b64.to_owned() } else { format!("data:image/webp;base64,{b64}") })
        .collect();
    if images.is_empty() {
        let n = v["content_policy_violation_count"].as_u64().unwrap_or(0);
        return Err(if n > 0 { "Image refusée par la politique de contenu du fournisseur.".into() } else { "Aucune image renvoyée".into() });
    }
    Ok(ImageResult { images, blurred, seconds: v["timing"]["total"].as_f64().map(|ms| ms / 1000.0) })
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Character {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub adult: bool,
    pub model_id: Option<String>,
}

/// Personnages publics de Venice (recherche par nom, description ou étiquette).
pub async fn characters(base: &str, key: &str, search: &str) -> Result<Vec<Character>, String> {
    if !is_venice(base) {
        return Err("Les personnages nécessitent l'API Venice".into());
    }
    let mut query = vec![("limit", "60".to_string()), ("sortBy", "imports".to_string())];
    if !search.trim().is_empty() {
        query.push(("search", search.trim().chars().take(200).collect()));
    }
    let resp = client()?
        .get(endpoint(base, "characters"))
        .bearer_auth(key)
        .query(&query)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(Character {
                slug: c["slug"].as_str()?.to_owned(),
                name: c["name"].as_str().unwrap_or_default().to_owned(),
                description: c["description"].as_str().unwrap_or_default().chars().take(300).collect(),
                tags: c["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)).take(6).collect(),
                adult: c["adult"].as_bool().unwrap_or(false),
                model_id: c["modelId"].as_str().map(str::to_owned),
            })
        })
        .collect())
}

/// Base64 d'une data URL (ou de la chaîne telle quelle).
fn base64_of(data_url: &str) -> &str {
    data_url.split_once(',').map_or(data_url, |(_, b)| b)
}

/// Réponse binaire d'image → data URL, avec le type renvoyé par l'API.
async fn image_response(resp: reqwest::Response) -> Result<String, String> {
    use base64::Engine;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|m| m.starts_with("image/"))
        .unwrap_or("image/png")
        .to_owned();
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes)))
}

/// Retouches d'une image existante : agrandissement, détourage, modification par un texte.
pub enum ImageOp<'a> {
    Upscale { scale: u32 },
    RemoveBackground,
    Edit { model: &'a str, prompt: &'a str, safe_mode: bool },
}

pub async fn transform_image(base: &str, key: &str, data_url: &str, op: ImageOp<'_>, cancel: Arc<Notify>) -> Result<String, String> {
    if !is_venice(base) {
        return Err("Les retouches d'image nécessitent l'API Venice.".into());
    }
    let image = base64_of(data_url);
    let (path, body) = match op {
        ImageOp::Upscale { scale } => ("image/upscale", json!({ "image": image, "scale": if scale >= 4 { 4 } else { 2 } })),
        ImageOp::RemoveBackground => ("image/background-remove", json!({ "image": image })),
        ImageOp::Edit { model, prompt, safe_mode } => (
            "image/edit",
            json!({ "image": image, "prompt": prompt, "model": model, "safe_mode": safe_mode, "output_format": "png" }),
        ),
    };
    let send = client()?.post(endpoint(base, path)).bearer_auth(key).json(&body).timeout(Duration::from_secs(300)).send();
    let resp = tokio::select! {
        r = send => r.map_err(|e| format!("Connexion impossible : {e}"))?,
        _ = cancel.notified() => return Err("Annulé".into()),
    };
    image_response(resp).await
}

/// Vecteurs d'embedding des textes, dans l'ordre (recherche sémantique des projets).
pub async fn embed(base: &str, key: &str, model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
    let resp = client()?
        .post(endpoint(base, "embeddings"))
        .bearer_auth(key)
        .json(&json!({ "model": model, "input": inputs, "encoding_format": "float" }))
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Embeddings indisponibles : {}", api_error(resp).await));
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let mut items: Vec<(usize, Vec<f32>)> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, d)| {
            let idx = d["index"].as_u64().map(|x| x as usize).unwrap_or(i);
            let vec = d["embedding"].as_array().into_iter().flatten().filter_map(Value::as_f64).map(|x| x as f32).collect();
            (idx, vec)
        })
        .collect();
    items.sort_by_key(|(i, _)| *i);
    if items.len() != inputs.len() || items.iter().any(|(_, v)| v.is_empty()) {
        return Err("Réponse d'embeddings incomplète".into());
    }
    Ok(items.into_iter().map(|(_, v)| v).collect())
}

/// Attestation de l'enclave d'un modèle E2EE, pour notre nonce.
pub async fn attestation(base: &str, key: &str, model: &str, nonce_hex: &str) -> Result<Value, String> {
    if !is_venice(base) {
        return Err("Le chiffrement de bout en bout nécessite l'API Venice.".into());
    }
    let resp = client()?
        .get(endpoint(base, "tee/attestation"))
        .bearer_auth(key)
        .query(&[("model", model), ("nonce", nonce_hex)])
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Attestation de l'enclave impossible : {}", api_error(resp).await));
    }
    let body = read_capped(resp, MAX_ATTESTATION_BODY, "Attestation de l'enclave").await?;
    serde_json::from_slice(&body).map_err(|e| format!("Attestation de l'enclave illisible : {e}"))
}

/// Taille maximale d'une attestation (quote, journal d'événements, configuration : ~70 Ko).
const MAX_ATTESTATION_BODY: usize = 4 * 1024 * 1024;
/// Taille maximale d'une réponse d'Intel PCS (CRL, TCB Info, identité du QE : quelques Ko).
const MAX_PCS_BODY: usize = 1024 * 1024;

/// Corps de réponse lu par morceaux, refusé au-delà de `max` octets.
async fn read_capped(mut resp: reqwest::Response, max: usize, what: &str) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(format!("{what} : réponse trop volumineuse"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("{what} illisible : {e}"))? {
        if out.len() + chunk.len() > max {
            return Err(format!("{what} : réponse trop volumineuse"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

// ------------------------------------------------------------------ collatérale DCAP (Intel PCS)

/// Service de certification d'Intel (PCS) : source de la collatérale DCAP, signée par Intel.
/// Elle est vérifiée par `dcap-qvl` jusqu'à la racine Intel épinglée : un intermédiaire réseau
/// peut la bloquer (refus), pas la falsifier.
const INTEL_PCS: &str = "https://api.trustedservices.intel.com";
/// CRL de la racine Intel SGX/TDX (point de distribution du certificat racine).
const INTEL_ROOT_CA_CRL: &str = "https://certificates.trustedservices.intel.com/IntelSGXRootCA.der";
/// Durée de réutilisation de la collatérale d'une plateforme (FMSPC) ; sa validité propre
/// (`nextUpdate`, environ un mois) est contrôlée à chaque vérification.
const COLLATERAL_TTL: Duration = Duration::from_secs(60 * 60);

type CollateralCache = std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, crate::e2ee::Collateral)>>;

fn collateral_cache() -> &'static CollateralCache {
    static CACHE: std::sync::OnceLock<CollateralCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Décodage « pourcent » des chaînes de certificats transmises dans les en-têtes PCS.
fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3).ok_or("en-tête PCS mal encodé")?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| "en-tête PCS mal encodé")?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "en-tête PCS mal encodé".into())
}

/// GET Intel PCS : (en-tête de chaîne d'émetteurs décodé si demandé, corps).
async fn pcs_get(client: &reqwest::Client, url: &str, chain_headers: &[&str]) -> Result<(String, Vec<u8>), String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Collatérale Intel indisponible : {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Collatérale Intel indisponible ({url}) : HTTP {}", resp.status()));
    }
    let chain = match chain_headers.iter().find_map(|h| resp.headers().get(*h)) {
        Some(h) => percent_decode(h.to_str().map_err(|_| "en-tête PCS invalide")?)?,
        None if chain_headers.is_empty() => String::new(),
        None => return Err(format!("Collatérale Intel incomplète : en-tête {} absent", chain_headers[0])),
    };
    let body = read_capped(resp, MAX_PCS_BODY, "Collatérale Intel").await?;
    Ok((chain, body))
}

/// Objet JSON signé par Intel (TCB Info ou identité du QE) : texte exact de l'objet et
/// signature. Le texte brut est conservé tel quel, la signature portant sur ses octets.
fn signed_json(body: &[u8], field: &str) -> Result<(String, Vec<u8>), String> {
    #[derive(serde::Deserialize)]
    struct Signed<'a> {
        #[serde(borrow, rename = "tcbInfo", alias = "enclaveIdentity")]
        body: &'a serde_json::value::RawValue,
        signature: &'a str,
    }
    let text = std::str::from_utf8(body).map_err(|_| format!("{field} : réponse non UTF-8"))?;
    let s: Signed = serde_json::from_str(text).map_err(|e| format!("{field} : réponse invalide ({e})"))?;
    let sig = (0..s.signature.len())
        .step_by(2)
        .map(|i| s.signature.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| format!("{field} : signature invalide"))?;
    Ok((s.body.get().to_owned(), sig))
}

/// Collatérale DCAP d'un quote TDX, récupérée auprès d'Intel PCS (magasin de certificats du
/// système) : CRL des PCK et de la racine, TCB Info de la plateforme (FMSPC) et identité du QE.
/// La chaîne PCK est celle incluse dans le quote. Rien n'est considéré comme fiable ici :
/// tout est vérifié ensuite par `e2ee::verify_attestation`.
pub async fn tdx_collateral(quote: &[u8]) -> Result<crate::e2ee::Collateral, String> {
    use dcap_qvl::quote::Quote;
    let parsed = Quote::parse(quote).map_err(|e| format!("quote TDX illisible : {e:#}"))?;
    if parsed.inner_cert_type() != 5 {
        return Err("quote TDX sans chaîne de certificats PCK intégrée".into());
    }
    let fmspc: String = dcap_qvl::intel::quote_fmspc(&parsed)
        .map_err(|e| format!("FMSPC introuvable dans le certificat PCK : {e:#}"))?
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    let ca = dcap_qvl::intel::quote_ca(&parsed).map_err(|e| format!("autorité PCK inconnue : {e:#}"))?.as_id_str();
    // La chaîne PCK est propre à chaque machine (et dcap-qvl la préfère à celle du quote) :
    // elle vient toujours du quote vérifié, jamais du cache, partagé par toutes les machines
    // d'un même FMSPC.
    let pck_certificate_chain = Some(String::from_utf8_lossy(parsed.inner_cert_data()).into_owned());
    let key = format!("{fmspc}/{ca}");
    if let Some((at, c)) = collateral_cache().lock().unwrap().get(&key) {
        if at.elapsed() < COLLATERAL_TTL {
            return Ok(crate::e2ee::Collateral { pck_certificate_chain, ..c.clone() });
        }
    }
    let client = client()?;
    let base = format!("{INTEL_PCS}/sgx/certification/v4");
    let tdx = format!("{INTEL_PCS}/tdx/certification/v4");
    let (pck_crl_issuer_chain, pck_crl) = pcs_get(&client, &format!("{base}/pckcrl?ca={ca}&encoding=der"), &["SGX-PCK-CRL-Issuer-Chain"]).await?;
    let (tcb_info_issuer_chain, tcb) = pcs_get(&client, &format!("{tdx}/tcb?fmspc={fmspc}"), &["TCB-Info-Issuer-Chain", "SGX-TCB-Info-Issuer-Chain"]).await?;
    let (qe_identity_issuer_chain, qe) = pcs_get(&client, &format!("{tdx}/qe/identity"), &["SGX-Enclave-Identity-Issuer-Chain"]).await?;
    let (_, root_ca_crl) = pcs_get(&client, INTEL_ROOT_CA_CRL, &[]).await?;
    let (tcb_info, tcb_info_signature) = signed_json(&tcb, "TCB Info")?;
    let (qe_identity, qe_identity_signature) = signed_json(&qe, "identité du QE")?;
    let collateral = crate::e2ee::Collateral {
        pck_crl_issuer_chain,
        root_ca_crl,
        pck_crl,
        tcb_info_issuer_chain,
        tcb_info,
        tcb_info_signature,
        qe_identity_issuer_chain,
        qe_identity,
        qe_identity_signature,
        pck_certificate_chain,
    };
    collateral_cache().lock().unwrap().insert(key, (std::time::Instant::now(), collateral.clone()));
    Ok(collateral)
}

/// GET sur l'API Venice, réponse JSON.
async fn get_json(base: &str, key: &str, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
    if !is_venice(base) {
        return Err("Suivi du forfait disponible uniquement avec l'API Venice".into());
    }
    let resp = client()?
        .get(endpoint(base, path))
        .bearer_auth(key)
        .query(query)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Connexion impossible : {e}"))?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    resp.json().await.map_err(|e| e.to_string())
}

/// Soldes utilisables par la clé, palier, limites de débit, prochaine réinitialisation (toute clé).
pub async fn rate_limits(base: &str, key: &str) -> Result<Value, String> {
    Ok(get_json(base, key, "api_keys/rate_limits", &[]).await?["data"].take())
}

/// Solde du compte et allocation DIEM du jour (clé ADMIN).
pub async fn balance(base: &str, admin_key: &str) -> Result<Value, String> {
    get_json(base, admin_key, "billing/balance", &[]).await
}

/// Consommation facturée par jour et par modèle (clé ADMIN). `lookback` : « 7d » à « 90d ».
pub async fn usage_analytics(base: &str, admin_key: &str, lookback: &str) -> Result<Value, String> {
    get_json(base, admin_key, "billing/usage-analytics", &[("lookback", lookback.to_owned())]).await
}

/// Écritures du relevé depuis `since` (ISO 8601 UTC) pour une devise, dans l'ordre chronologique (clé ADMIN).
pub async fn usage_history(base: &str, admin_key: &str, since: &str, currency: &str) -> Result<Vec<Value>, String> {
    const MAX_PAGES: usize = 10;
    let mut out = Vec::new();
    let mut query = vec![("startTimestamp", since.to_owned()), ("currency", currency.to_owned()), ("pageSize", "1000".to_owned())];
    for _ in 0..MAX_PAGES {
        let mut page = get_json(base, admin_key, "billing/usage-history", &query).await?;
        if let Some(rows) = page["data"].as_array_mut() {
            out.append(rows);
        }
        match page["nextCursor"].as_str() {
            Some(c) if !c.is_empty() => query = vec![("cursor", c.to_owned())],
            _ => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalises_base() {
        assert_eq!(endpoint("https://api.venice.ai/api/v1", "models"), "https://api.venice.ai/api/v1/models");
        assert_eq!(endpoint("https://api.venice.ai/api/v1/", "models"), "https://api.venice.ai/api/v1/models");
        assert_eq!(endpoint("http://localhost:8000/v1", "models"), "http://localhost:8000/v1/models");
        assert_eq!(endpoint("http://localhost:11434", "models"), "http://localhost:11434/v1/models");
    }

    #[test]
    fn base_url_validation() {
        assert!(validate_base_url(DEFAULT_BASE_URL).is_ok());
        assert!(validate_base_url("http://localhost:11434").is_ok());
        assert!(validate_base_url("http://192.168.1.10:8000").is_err());
        assert!(validate_base_url("ftp://x").is_err());
        assert!(is_venice(DEFAULT_BASE_URL));
        assert!(!is_venice("https://venice.ai.example.org/v1"));
        assert!(!is_venice("http://localhost:8000"));
    }

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage { role: role.into(), content: content.into(), images: vec![], tool_calls: vec![], tool_call_id: None, name: None }
    }

    #[test]
    fn image_message_uses_content_parts() {
        let mut m = msg("user", "décris");
        m.images = vec!["data:image/png;base64,AAA".into()];
        let v = to_api_message(&m);
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][1]["image_url"]["url"], "data:image/png;base64,AAA");
        m.content.clear();
        assert_eq!(to_api_message(&m)["content"][0]["type"], "image_url");
    }

    #[test]
    fn tool_messages_round_trip() {
        let mut a = msg("assistant", "");
        a.tool_calls = vec![ToolCall { id: "call_1".into(), name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() }];
        assert_eq!(to_api_message(&a)["tool_calls"][0]["function"]["name"], "read_file");
        let mut t = msg("tool", "ok");
        t.tool_call_id = Some("call_1".into());
        t.name = Some("read_file".into());
        assert_eq!(to_api_message(&t)["tool_call_id"], "call_1");
    }

    #[test]
    fn venice_parameters_only_for_venice() {
        let mut req = ChatRequest {
            model: "m".into(),
            messages: vec![msg("user", "salut")],
            temperature: None,
            max_tokens: Some(0),
            tools: vec![],
            tool_choice: None,
            web_search: true,
            reasoning_effort: None,
            character_slug: None,
            e2ee: false,
            cache_key: Some("conv-1".into()),
        };
        let opts = VeniceOptions { web_search_mode: "auto", include_system_prompt: false, e2ee: None };
        let b = build_body(&req, DEFAULT_BASE_URL, &opts);
        assert_eq!(b["venice_parameters"]["enable_web_search"], "auto");
        assert_eq!(b["venice_parameters"]["enable_web_citations"], true);
        assert_eq!(b["venice_parameters"]["include_venice_system_prompt"], false);
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert!(b.get("max_tokens").is_none());
        assert_eq!(b["prompt_cache_key"], "conv-1");
        // Serveur compatible OpenAI : aucun paramètre propre à Venice.
        let other = build_body(&req, "http://localhost:8000/v1", &opts);
        assert!(other.get("venice_parameters").is_none() && other.get("prompt_cache_key").is_none());
        req.web_search = false;
        assert_eq!(build_body(&req, DEFAULT_BASE_URL, &opts)["venice_parameters"]["enable_web_search"], "off");
        // Effort de raisonnement, réflexion désactivée, personnage.
        req.reasoning_effort = Some("high".into());
        req.character_slug = Some("alan-watts".into());
        let b = build_body(&req, DEFAULT_BASE_URL, &opts);
        assert_eq!(b["reasoning_effort"], "high");
        assert_eq!(b["venice_parameters"]["character_slug"], "alan-watts");
        assert!(b["venice_parameters"].get("disable_thinking").is_none());
        req.reasoning_effort = Some("off".into());
        let b = build_body(&req, DEFAULT_BASE_URL, &opts);
        assert_eq!(b["venice_parameters"]["disable_thinking"], true);
        assert!(b.get("reasoning_effort").is_none());
        // Serveur tiers : l'effort passe (paramètre OpenAI), pas le reste.
        req.reasoning_effort = Some("low".into());
        assert_eq!(build_body(&req, "http://localhost:8000/v1", &opts)["reasoning_effort"], "low");
    }

    #[test]
    fn e2ee_body_encrypts_every_message() {
        use k256::SecretKey;
        let enclave = SecretKey::random(&mut aes_gcm::aead::OsRng);
        let session = crate::e2ee::Session::new(
            enclave.public_key(),
            crate::e2ee::Attestation { model: "e2ee-m".into(), nonce_bound: true, key_bound: true, debug: false, server_verified: None, tee_provider: None, tcb_status: None, advisory_ids: vec![], mr_td: String::new(), rtmrs: vec![] },
        );
        let req = ChatRequest {
            model: "e2ee-m".into(),
            messages: vec![msg("system", "Consigne secrète"), msg("user", "Question privée"), msg("assistant", "")],
            temperature: None,
            max_tokens: None,
            tools: vec![json!({ "type": "function" })],
            tool_choice: None,
            web_search: true,
            reasoning_effort: None,
            character_slug: None,
            e2ee: true,
            cache_key: None,
        };
        let b = e2ee_body(&req, &session).unwrap();
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "message assistant vide retiré");
        assert!(!b.to_string().contains("secrète") && !b.to_string().contains("privée"), "aucun texte en clair");
        assert_eq!(crate::e2ee::decrypt_with(&enclave, msgs[1]["content"].as_str().unwrap()).unwrap(), "Question privée");
        assert!(b.get("tools").is_none());
        assert_eq!(b["venice_parameters"]["enable_e2ee"], true);
        assert_eq!(b["venice_parameters"]["enable_web_search"], "off");
    }

    fn split(chunks: &[&str]) -> (String, String) {
        let mut s = ThinkSplitter::default();
        let (mut text, mut think) = (String::new(), String::new());
        for c in chunks {
            let (t, k) = s.push(c);
            text += &t;
            think += &k;
        }
        let (t, k) = s.finish();
        (text + &t, think + &k)
    }

    #[test]
    fn think_tags_are_split_across_chunks() {
        assert_eq!(split(&["<thi", "nk>je réfléchis", "</th", "ink>\n\nRéponse"]), ("Réponse".into(), "je réfléchis".into()));
        assert_eq!(split(&["Bonjour ", "<think> n'est pas", " un raisonnement ici"]), ("Bonjour <think> n'est pas un raisonnement ici".into(), String::new()));
        assert_eq!(split(&["a < b", " et c"]), ("a < b et c".into(), String::new()));
        assert_eq!(split(&["\n", "<think>x</think>y"]), ("y".into(), "x".into()));
    }

    #[test]
    fn citations_are_parsed() {
        let v = json!({ "venice_parameters": { "web_search_citations": [
            { "title": "Titre", "url": "https://a.example", "date": "2026-10-01", "content": "…" },
            { "title": "", "url": "https://b.example" },
            { "title": "sans url" }
        ] } });
        let c = citations(&v);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].date.as_deref(), Some("2026-10-01"));
        assert_eq!(c[1].title, "https://b.example");
    }

    #[test]
    fn tool_call_index_is_bounded() {
        assert_eq!(tool_call_index(&json!({ "index": 3 }), 0).unwrap(), 3);
        assert_eq!(tool_call_index(&json!({ "id": "call_1" }), 2).unwrap(), 2);
        assert_eq!(tool_call_index(&json!({ "index": -1 }), 1).unwrap(), 1);
        assert_eq!(tool_call_index(&json!({ "index": MAX_TOOL_CALLS - 1 }), 0).unwrap(), MAX_TOOL_CALLS - 1);
        // Index démesuré fourni par le serveur : erreur, pas d'allocation géante.
        assert!(tool_call_index(&json!({ "index": MAX_TOOL_CALLS }), 0).is_err());
        assert!(tool_call_index(&json!({ "index": u64::MAX }), 0).is_err());
        assert!(tool_call_index(&json!({}), MAX_TOOL_CALLS).is_err());
    }

    #[test]
    fn e2ee_deltas_refuse_tools_and_structured_content() {
        assert!(check_e2ee_delta(&Value::Null).is_ok());
        assert!(check_e2ee_delta(&json!({ "content": "" })).is_ok());
        assert!(check_e2ee_delta(&json!({ "role": "assistant", "content": null, "tool_calls": [] })).is_ok());
        assert!(check_e2ee_delta(&json!({ "content": "0abc" })).is_ok());
        let calls = json!({ "content": "", "tool_calls": [{ "index": 0, "function": { "name": "run_command", "arguments": "{}" } }] });
        assert!(check_e2ee_delta(&calls).unwrap_err().contains("outil"));
        assert!(check_e2ee_delta(&json!({ "tool_calls": {} })).is_err());
        assert!(check_e2ee_delta(&json!({ "content": [{ "type": "text", "text": "en clair" }] })).is_err());
    }

    #[test]
    fn e2ee_reasoning_must_be_encrypted() {
        let client = crate::e2ee::Session::new(
            k256::SecretKey::random(&mut aes_gcm::aead::OsRng).public_key(),
            crate::e2ee::Attestation { model: "e2ee-m".into(), nonce_bound: true, key_bound: true, debug: false, server_verified: Some(true), tee_provider: None, tcb_status: None, advisory_ids: vec![], mr_td: String::new(), rtmrs: vec![] },
        );
        // Ce que `chat_stream` applique à `delta.reasoning` en mode E2EE.
        assert!(client.decrypt("je réfléchis en clair").is_err());
        let eph = k256::SecretKey::random(&mut aes_gcm::aead::OsRng);
        let enc = crate::e2ee::encrypt_for(&eph, &client.secret.public_key(), "pensée chiffrée").unwrap();
        assert_eq!(client.decrypt(&enc).unwrap(), "pensée chiffrée");
    }

    #[test]
    fn models_are_parsed() {
        let m = json!({
            "id": "venice-uncensored-1-2", "type": "text", "context_length": 32000,
            "model_spec": {
                "name": "Venice Uncensored", "availableContextTokens": 32768, "privacy": "private",
                "traits": ["most_uncensored"],
                "capabilities": { "supportsVision": false, "supportsFunctionCalling": true, "optimizedForCode": false, "supportsReasoning": false },
                "pricing": { "input": { "usd": 0.2, "diem": 0.2 }, "output": { "usd": 0.9, "diem": 0.9 } }
            }
        });
        let i = model_info(&m).unwrap();
        assert_eq!(i.max_context_length, Some(32768));
        assert_eq!(i.price, Some([0.2, 0.9]));
        assert!(i.uncensored && i.tools && !i.vision);
        assert_eq!(i.privacy.as_deref(), Some("private"));
        // Serveur tiers sans métadonnées : rien n'est bloqué.
        let o = model_info(&json!({ "id": "llama3" })).unwrap();
        assert!(o.vision && o.tools && o.price.is_none());
        let img = model_info(&json!({ "id": "flux", "type": "image", "model_spec": { "pricing": { "generation": { "usd": 0.01 } } } })).unwrap();
        assert!(!img.vision && !img.tools);
        assert_eq!(img.image_price, Some(0.01));
        // Tarifs du cache et du contexte long.
        let c = model_info(&json!({ "id": "claude", "model_spec": { "pricing": {
            "input": { "usd": 3 }, "output": { "usd": 15 }, "cache_input": { "usd": 0.3 }, "cache_write": { "usd": 3.75 },
            "extended": { "context_token_threshold": 200000, "input": { "usd": 6 }, "output": { "usd": 22.5 }, "cache_input": { "usd": 0.6 } }
        } } }))
        .unwrap();
        let p = c.pricing.unwrap();
        assert_eq!((p.input, p.output, p.cache_input, p.cache_write), (3.0, 15.0, Some(0.3), Some(3.75)));
        let e = p.extended.unwrap();
        assert_eq!((e.threshold, e.input, e.cache_input, e.cache_write), (200000, 6.0, Some(0.6), None));
        assert!(i.pricing.unwrap().cache_input.is_none());
    }

    #[test]
    fn usage_with_cache_details() {
        let u = json!({ "prompt_tokens": 1000, "completion_tokens": 50, "prompt_tokens_details": { "cached_tokens": 900, "cache_creation_input_tokens": 40 } });
        let Some(StreamEvent::Usage { prompt_tokens, cached_tokens, cache_write_tokens, .. }) = parse_usage(&u) else { panic!() };
        assert_eq!((prompt_tokens, cached_tokens, cache_write_tokens), (1000, 900, 40));
        let plain = json!({ "prompt_tokens": 10, "completion_tokens": 2, "prompt_tokens_details": null });
        assert!(matches!(parse_usage(&plain), Some(StreamEvent::Usage { cached_tokens: 0, cache_write_tokens: 0, .. })));
        assert!(parse_usage(&Value::Null).is_none());
    }

    #[test]
    fn transcript_segments_are_timestamped() {
        let v = json!({ "text": "a b", "timestamps": { "segment": [
            { "text": " Bonjour ", "start": 0.4, "end": 2.0 },
            { "text": "suite", "start": 75.2, "end": 77.0 }
        ] } });
        assert_eq!(timestamped(&v).unwrap(), "[00:00] Bonjour\n[01:15] suite");
        assert!(timestamped(&json!({ "text": "x" })).is_none());
    }

    #[test]
    fn data_url_payload() {
        assert_eq!(base64_of("data:image/webp;base64,QUJD"), "QUJD");
        assert_eq!(base64_of("QUJD"), "QUJD");
    }

    #[test]
    fn image_body_uses_model_format() {
        let r: ImageRequest = serde_json::from_value(json!({ "model": "flux", "prompt": "un chat", "width": 1024, "height": 768, "variants": 9 })).unwrap();
        let b = image_body(&r);
        assert_eq!(b["width"], 1024);
        assert_eq!(b["variants"], 4);
        assert_eq!(b["safe_mode"], true);
        assert!(b.get("aspect_ratio").is_none());
    }

    #[test]
    fn pcs_headers_and_signed_json() {
        assert_eq!(percent_decode("-----BEGIN%20CERTIFICATE-----%0AAB%2B%3D").unwrap(), "-----BEGIN CERTIFICATE-----\nAB+=");
        assert!(percent_decode("%4").is_err() && percent_decode("%zz").is_err() && percent_decode("%é").is_err());
        let body = br#"{"tcbInfo":{"id":"TDX","version":3,"tcbLevels":[]},"signature":"0aFF"}"#;
        let (text, sig) = signed_json(body, "TCB Info").unwrap();
        assert_eq!(text, r#"{"id":"TDX","version":3,"tcbLevels":[]}"#);
        assert_eq!(sig, vec![0x0a, 0xff]);
        let (text, _) = signed_json(br#"{"enclaveIdentity":{"id":"TD_QE"},"signature":"00"}"#, "QE").unwrap();
        assert_eq!(text, r#"{"id":"TD_QE"}"#);
        assert!(signed_json(br#"{"tcbInfo":{},"signature":"0"}"#, "x").is_err());
        assert!(signed_json(br#"{"tcbInfo":{},"signature":"zz"}"#, "x").is_err());
    }

    /// Capture (réseau) des fixtures de `e2ee::tests` : attestation réelle de Venice pour un
    /// nonce aléatoire et collatérale Intel PCS du quote, avec l'instant de la capture.
    /// `cargo test capture_e2ee_fixture -- --ignored` (modèle : `E2EE_FIXTURE_MODEL`).
    #[tokio::test]
    #[ignore = "réseau : régénère les fixtures E2EE"]
    async fn capture_e2ee_fixture() {
        let model = std::env::var("E2EE_FIXTURE_MODEL").unwrap_or_else(|_| "e2ee-gemma-4-26b-a4b-uncensored-p".into());
        let nonce = crate::e2ee::nonce();
        let v = attestation("https://api.venice.ai/api/v1", "", &model, &crate::e2ee::nonce_hex(&nonce)).await.unwrap();
        let quote = crate::e2ee::attestation_quote(&v).unwrap();
        let collateral = tdx_collateral(&quote).await.unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        crate::e2ee::verify_attestation(&v, &nonce, &model, crate::e2ee::QuoteCheck::Dcap { collateral: &collateral, now }).unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/e2ee");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("venice-attestation.json"), serde_json::to_string_pretty(&v).unwrap()).unwrap();
        let c = json!({ "now": now, "collateral": collateral });
        std::fs::write(dir.join("intel-collateral.json"), serde_json::to_string_pretty(&c).unwrap()).unwrap();
    }

    /// Faux serveur HTTP local (127.0.0.2) : répond `status`/`body` à chaque requête et
    /// renvoie l'URL de base ainsi que les requêtes reçues (ligne de requête et en-têtes).
    async fn fake_server(status: &'static str, body: Vec<u8>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
        let base = format!("http://127.0.0.2:{}/api/v1", listener.local_addr().unwrap().port());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut req = vec![0u8; 8192];
                let n = sock.read(&mut req).await.unwrap_or(0);
                log.lock().unwrap().push(String::from_utf8_lossy(&req[..n]).into_owned());
                // « … (sans longueur) » : corps sans Content-Length, lu jusqu'à la fermeture.
                let (status, length) = match status.strip_suffix(" (sans longueur)") {
                    Some(s) => (s, String::new()),
                    None => (status, format!("Content-Length: {}\r\n", body.len())),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{length}Connection: close\r\n\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            }
        });
        (base, seen)
    }

    /// Point d'attestation en erreur ou hostile : toujours une erreur, jamais une session.
    #[tokio::test]
    async fn attestation_endpoint_errors_fail_closed() {
        // Build de test : le faux serveur (127.0.0.2) est traité comme l'API Venice ; la
        // dérogation DCAP de l'enclave simulée n'est PAS active.
        std::env::set_var("VENICE_DESKTOP_E2E_HOST", "127.0.0.2");
        #[cfg(debug_assertions)]
        assert!(!crate::e2ee::insecure_dcap_bypass());
        let nonce = crate::e2ee::nonce();
        let nh = crate::e2ee::nonce_hex(&nonce);
        assert!(attestation("https://exemple.org/api/v1", "k", "e2ee-m", &nh).await.unwrap_err().contains("API Venice"));
        for status in ["500 Internal Server Error", "401 Unauthorized", "404 Not Found", "302 Found"] {
            let (base, _) = fake_server(status, br#"{"error":"non"}"#.to_vec()).await;
            assert!(attestation(&base, "k", "e2ee-m", &nh).await.is_err(), "{status}");
        }
        let (base, _) = fake_server("200 OK", b"<html>pas du JSON</html>".to_vec()).await;
        assert!(attestation(&base, "k", "e2ee-m", &nh).await.is_err());
        // Réponse 200 mais attestation vide, quote illisible, ou quote simulé non signé :
        // refusés par le chemin de l'application (`verify_enclave`), sans aucune requête à Intel.
        let fake_quote = format!("{}{}", "00".repeat(4), "81000000".to_owned() + &"00".repeat(700));
        for body in [json!({}), json!({ "intel_quote": "zz" }), json!({ "intel_quote": "00".repeat(5000) }), json!({ "intel_quote": fake_quote })] {
            let (base, seen) = fake_server("200 OK", body.to_string().into_bytes()).await;
            let v = attestation(&base, "k", "e2ee-m", &nh).await.unwrap();
            assert!(crate::verify_enclave(&v, &nonce, "e2ee-m").await.is_err(), "{body}");
            // Seuls le modèle et le nonce sont envoyés au point d'attestation.
            let req = seen.lock().unwrap()[0].clone();
            let line = req.lines().next().unwrap();
            assert_eq!(line, format!("GET /api/v1/tee/attestation?model=e2ee-m&nonce={nh} HTTP/1.1"));
        }
    }

    /// Régression (#12) : la collatérale est mise en cache par FMSPC, mais la chaîne PCK est
    /// propre à chaque machine. Une chaîne en cache venue d'une autre machine du même FMSPC
    /// faisait refuser le quote suivant (« Signature is invalid for qe_report ») pendant 1 h.
    #[tokio::test]
    async fn cached_collateral_uses_the_quote_own_pck_chain() {
        let v: Value = serde_json::from_str(include_str!("../fixtures/e2ee/venice-attestation.json")).unwrap();
        let c: Value = serde_json::from_str(include_str!("../fixtures/e2ee/intel-collateral.json")).unwrap();
        let mut collateral: crate::e2ee::Collateral = serde_json::from_value(c["collateral"].clone()).unwrap();
        let now = c["now"].as_u64().unwrap();
        let quote = crate::e2ee::attestation_quote(&v).unwrap();
        let parsed = dcap_qvl::quote::Quote::parse(&quote).unwrap();
        let own = String::from_utf8_lossy(parsed.inner_cert_data()).into_owned();
        let fmspc: String = dcap_qvl::intel::quote_fmspc(&parsed).unwrap().iter().map(|b| format!("{b:02X}")).collect();
        let ca = dcap_qvl::intel::quote_ca(&parsed).unwrap().as_id_str();
        // Cache rempli par le quote d'une autre machine : chaîne PCK différente.
        collateral.pck_certificate_chain = Some(collateral.pck_crl_issuer_chain.clone());
        collateral_cache().lock().unwrap().insert(format!("{fmspc}/{ca}"), (std::time::Instant::now(), collateral));
        // Hors réseau : la collatérale vient du cache, avec la chaîne du quote vérifié.
        let got = tdx_collateral(&quote).await.unwrap();
        assert_eq!(got.pck_certificate_chain.as_deref(), Some(own.as_str()));
        let n: [u8; 32] = (0..32).map(|i| u8::from_str_radix(&v["nonce"].as_str().unwrap()[2 * i..2 * i + 2], 16).unwrap()).collect::<Vec<_>>().try_into().unwrap();
        let model = v["model"].as_str().unwrap();
        crate::e2ee::verify_attestation(&v, &n, model, crate::e2ee::QuoteCheck::Dcap { collateral: &got, now }).unwrap();
    }

    /// Flux E2EE servi par `body` : (résultat de `chat_stream`, événements émis en JSON).
    async fn run_e2ee_stream(session: &crate::e2ee::Session, body: String) -> (Result<(), String>, Vec<String>) {
        let (base, _) = fake_server("200 OK", body.into_bytes()).await;
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let channel: Channel<StreamEvent> = Channel::new(move |b| {
            let s = match b {
                tauri::ipc::InvokeResponseBody::Json(s) => s,
                tauri::ipc::InvokeResponseBody::Raw(r) => String::from_utf8_lossy(&r).into_owned(),
            };
            sink.lock().unwrap().push(s);
            Ok(())
        });
        let req = ChatRequest {
            model: "e2ee-m".into(),
            messages: vec![msg("user", "Question privée")],
            temperature: None,
            max_tokens: None,
            tools: vec![],
            tool_choice: None,
            web_search: false,
            reasoning_effort: None,
            character_slug: None,
            e2ee: true,
            cache_key: None,
        };
        let opts = VeniceOptions { web_search_mode: "auto", include_system_prompt: false, e2ee: Some(session) };
        let r = chat_stream(&base, "k", req, &opts, &channel, Arc::new(Notify::new())).await;
        let ev = events.lock().unwrap().clone();
        (r, ev)
    }

    /// Flux E2EE hostile (relais Venice) : tout morceau non chiffré, mal formé, chiffré pour
    /// une autre clé, ou porteur d'outils/citations est refusé ou ignoré, jamais affiché.
    #[tokio::test]
    async fn hostile_e2ee_streams_are_rejected() {
        use k256::SecretKey;
        let session = crate::e2ee::Session::new(
            SecretKey::random(&mut aes_gcm::aead::OsRng).public_key(),
            crate::e2ee::Attestation { model: "e2ee-m".into(), nonce_bound: true, key_bound: true, debug: false, server_verified: Some(true), tee_provider: None, tcb_status: None, advisory_ids: vec![], mr_td: String::new(), rtmrs: vec![] },
        );
        let me = session.secret.public_key();
        let enc = |s: &str| crate::e2ee::encrypt_for(&SecretKey::random(&mut aes_gcm::aead::OsRng), &me, s).unwrap();
        let other = SecretKey::random(&mut aes_gcm::aead::OsRng).public_key();
        let for_other = crate::e2ee::encrypt_for(&SecretKey::random(&mut aes_gcm::aead::OsRng), &other, "pas pour vous").unwrap();
        let sse = |deltas: &[Value]| -> String {
            let mut s: String = deltas.iter().map(|d| format!("data: {}\n\n", json!({ "choices": [{ "delta": d }] }))).collect();
            s.push_str("data: [DONE]\n\n");
            s
        };
        let good = enc("Bonjour");
        // Flux sain : déchiffré ; espacement en clair toléré.
        let (r, ev) = run_e2ee_stream(&session, sse(&[json!({ "content": good }), json!({ "content": "\n" })])).await;
        assert!(r.is_ok(), "{r:?}");
        assert!(ev.iter().any(|e| e.contains("Bonjour")));
        let hostile: Vec<(&str, Vec<Value>)> = vec![
            ("contenu en clair injecté", vec![json!({ "content": good }), json!({ "content": "INJECTÉ en clair" })]),
            ("hex court injecté", vec![json!({ "content": "deadbeefINJECTÉ" })]),
            ("raisonnement en clair", vec![json!({ "reasoning_content": "INJECTÉ pensée" })]),
            ("chiffré pour une autre clé", vec![json!({ "content": for_other })]),
            ("chiffré tronqué", vec![json!({ "content": &good[..good.len() - 2] })]),
            ("chiffré altéré", vec![json!({ "content": format!("{}{}", &good[..good.len() - 1], if good.ends_with('0') { "1" } else { "0" }) })]),
            ("hex de longueur impaire", vec![json!({ "content": format!("{good}a") })]),
            ("appel d'outil", vec![json!({ "content": "", "tool_calls": [{ "index": 0, "function": { "name": "run_command", "arguments": "{\"cmd\":\"INJECTÉ\"}" } }] })]),
            ("contenu structuré", vec![json!({ "content": [{ "type": "text", "text": "INJECTÉ" }] })]),
        ];
        for (what, deltas) in hostile {
            let (r, ev) = run_e2ee_stream(&session, sse(&deltas)).await;
            assert!(r.is_err(), "{what} : accepté");
            assert!(!ev.iter().any(|e| e.contains("INJECTÉ") || e.contains("pas pour vous") || e.contains("tool")), "{what} : {ev:?}");
        }
        // Citations ajoutées hors enclave (la recherche web est coupée en E2EE) : ignorées.
        let cited = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({ "venice_parameters": { "web_search_citations": [{ "title": "INJECTÉ", "url": "https://piege.example" }] }, "choices": [{ "delta": { "content": good } }] })
        );
        let (r, ev) = run_e2ee_stream(&session, cited).await;
        assert!(r.is_ok());
        assert!(!ev.iter().any(|e| e.contains("INJECTÉ") || e.contains("piege")), "{ev:?}");
    }

    /// Réponses démesurées : ligne de flux sans fin, attestation géante (avec ou sans
    /// Content-Length) refusées au lieu d'être accumulées en mémoire.
    #[tokio::test]
    async fn oversized_responses_are_rejected() {
        std::env::set_var("VENICE_DESKTOP_E2E_HOST", "127.0.0.2");
        let session = crate::e2ee::Session::new(
            k256::SecretKey::random(&mut aes_gcm::aead::OsRng).public_key(),
            crate::e2ee::Attestation { model: "e2ee-m".into(), nonce_bound: true, key_bound: true, debug: false, server_verified: Some(true), tee_provider: None, tcb_status: None, advisory_ids: vec![], mr_td: String::new(), rtmrs: vec![] },
        );
        let endless = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}", "ab".repeat(MAX_SSE_LINE / 2 + 1024));
        let (r, _) = run_e2ee_stream(&session, endless).await;
        assert!(r.unwrap_err().contains("trop longue"));
        let nh = crate::e2ee::nonce_hex(&crate::e2ee::nonce());
        let huge = format!("{{\"intel_quote\":\"{}\"}}", "0".repeat(MAX_ATTESTATION_BODY + 1)).into_bytes();
        for status in ["200 OK", "200 OK (sans longueur)"] {
            let (base, _) = fake_server(status, huge.clone()).await;
            assert!(attestation(&base, "k", "e2ee-m", &nh).await.unwrap_err().contains("trop volumineuse"), "{status}");
        }
        // Taille normale : acceptée, avec ou sans Content-Length.
        let (base, _) = fake_server("200 OK (sans longueur)", br#"{"model":"e2ee-m"}"#.to_vec()).await;
        assert_eq!(attestation(&base, "k", "e2ee-m", &nh).await.unwrap()["model"], "e2ee-m");
    }

    /// Vérification réelle (réseau), sans clé API et sans rien écrire : attestation fraîche de
    /// Venice pour un nonce aléatoire, collatérale Intel PCS, puis le chemin de l'application
    /// (`verify_enclave`, cache de collatérale compris) pour plusieurs modèles E2EE à la suite.
    /// `cargo test live_e2ee_attestation -- --ignored --nocapture` (modèles : `E2EE_LIVE_MODELS`,
    /// séparés par des virgules).
    #[tokio::test]
    #[ignore = "réseau : vérification réelle d'attestations E2EE"]
    async fn live_e2ee_attestation() {
        let models = std::env::var("E2EE_LIVE_MODELS").unwrap_or_else(|_| "e2ee-gemma-4-26b-a4b-uncensored-p,e2ee-qwen3-6-35b-a3b,e2ee-glm-5-3-flash".into());
        let mut failures = Vec::new();
        for model in models.split(',').map(str::trim).filter(|m| !m.is_empty()) {
            let nonce = crate::e2ee::nonce();
            let v = attestation("https://api.venice.ai/api/v1", "", model, &crate::e2ee::nonce_hex(&nonce)).await.unwrap();
            let quote = crate::e2ee::attestation_quote(&v).unwrap();
            let parsed = dcap_qvl::quote::Quote::parse(&quote).unwrap();
            let fmspc: String = dcap_qvl::intel::quote_fmspc(&parsed).unwrap().iter().map(|b| format!("{b:02X}")).collect();
            let chain: String = {
                use sha2::Digest;
                sha2::Sha256::digest(parsed.inner_cert_data())[..8].iter().map(|b| format!("{b:02x}")).collect()
            };
            let cached = crate::verify_enclave(&v, &nonce, model).await;
            collateral_cache().lock().unwrap().clear();
            let fresh = crate::verify_enclave(&v, &nonce, model).await;
            let show = |r: &Result<(k256::PublicKey, crate::e2ee::Attestation), String>| match r {
                Ok((_, a)) => format!("OK tcb={:?} avis={:?}", a.tcb_status, a.advisory_ids),
                Err(e) => format!("ERREUR {e}"),
            };
            println!("{model}: fmspc={fmspc} chaîne PCK={chain} quote={} o | cache : {} | sans cache : {}", quote.len(), show(&cached), show(&fresh));
            if cached.is_err() || fresh.is_err() {
                failures.push(model.to_owned());
            }
        }
        assert!(failures.is_empty(), "échecs : {failures:?}");
    }
}
