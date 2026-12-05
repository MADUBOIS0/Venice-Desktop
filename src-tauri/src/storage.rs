//! Stockage local en JSON, sans base de données ni service tiers.
//!   <config>/settings.json (en clair) + prompts.json (instructions et modèles, chiffrés)
//!   <data>/conversations/<id>.json + index.json

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;

type R<T> = Result<T, String>;

/// Sérialise les read-modify-write des fichiers partagés (index des conversations, journal de
/// consommation, dossiers autorisés) : plusieurs agents écrivent en parallèle, il ne faut donc
/// jamais relire puis réécrire un fichier sans tenir ce verrou, sinon une écriture en écraserait
/// une autre (perte d'historique ou de comptage).
static STORAGE_LOCK: Mutex<()> = Mutex::new(());

/// Verrou global du stockage. Les fonctions appelées sous ce verrou (`read_index`,
/// `rebuild_index`, `load_usage`…) ne le reprennent jamais, pour éviter tout deadlock.
fn lock_storage() -> std::sync::MutexGuard<'static, ()> {
    STORAGE_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub base_url: String,
    pub default_model: String,
    /// Ancien champ (instruction unique), repris dans `system_prompts` à la migration.
    pub system_prompt: String,
    /// Instructions système enregistrées, au choix par conversation.
    pub system_prompts: Vec<SystemPrompt>,
    /// Instructions des nouvelles conversations (id ; vide = aucune).
    pub default_prompt: String,
    /// Modèles de messages, insérés en tapant « / » dans la zone de saisie.
    pub prompt_templates: Vec<SystemPrompt>,
    /// Alerte quand le solde USD descend sous ce montant (None = pas d'alerte).
    pub balance_alert: Option<f64>,
    /// Budget mensuel estimé, en $ (None = pas de budget).
    pub monthly_budget: Option<f64>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub theme: String,
    pub send_on_enter: bool,
    /// « venice » (recherche intégrée de l'API), « brave » / « google » (outil web_search via
    /// /augment/search) ou « searxng » (instance auto-hébergée).
    pub web_search_provider: String,
    /// Recherche intégrée : « auto » (le modèle décide) ou « on » (à chaque message).
    pub web_search_mode: String,
    pub searxng_url: String,
    /// Recherche web activée par défaut dans les nouvelles conversations.
    pub web_search_default: bool,
    /// Vide = modèle par défaut désigné par Venice.
    pub code_model: String,
    /// Ajoute l'invite système de Venice aux nôtres (désactivé : comportement prévisible de l'agent).
    pub venice_system_prompt: bool,
    /// N'afficher que les modèles « privés » (exécutés par Venice, sans conservation des données).
    pub private_only: bool,
    /// Délai max d'une commande du mode Code, en secondes.
    pub command_timeout: u64,
    /// Outils MCP exécutés sans demander (noms exposés).
    pub mcp_always_allow: Vec<String>,
    /// Nombre max d'étapes (appels au modèle) d'un tour de l'agent de code.
    pub max_steps: u32,
    /// Nombre max d'exécutions (agents, générations) simultanées ; les suivantes attendent.
    pub max_parallel_runs: u32,
    /// Mode d'approbation des nouvelles sessions de code : "ask", "acceptEdits" ou "auto".
    pub default_permission: String,
    /// Relance l'agent s'il s'arrête en annonçant une action sans l'exécuter.
    pub auto_continue: bool,
    /// Résume automatiquement l'historique au-delà de ce pourcentage du contexte (0 = jamais).
    pub auto_compact_percent: u32,
    pub check_updates: bool,
    pub skipped_version: String,
    /// Shell de l'agent : « auto », « bash » (Git Bash), « pwsh » ou « powershell » (Windows).
    pub shell: String,
    /// Tarifs personnalisés en $ par million de tokens : « préfixe de modèle » → [entrée, sortie].
    /// Par défaut, les tarifs publiés par l'API (liste des modèles) sont utilisés.
    pub prices: std::collections::BTreeMap<String, [f64; 2]>,
    /// Dictée vocale : modèle de transcription, langue (vide = détection) et serveur dédié (vide = API Venice).
    pub transcription_model: String,
    pub transcription_language: String,
    pub transcription_url: String,
    /// Termes à favoriser par la transcription (un par ligne ou séparés par des virgules).
    pub transcription_vocabulary: String,
    /// Transcription de fichiers : segments horodatés.
    pub transcription_timestamps: bool,
    /// Voix clonées : identifiant (`vv_…`), nom et modèle associé.
    pub cloned_voices: Vec<ClonedVoice>,
    /// Modèles vidéo et musique (vide = défaut de Venice).
    pub video_model: String,
    pub music_model: String,
    /// Lecture à voix haute : modèle, voix et vitesse.
    pub tts_model: String,
    pub tts_voice: String,
    pub tts_speed: f32,
    /// Génération d'images : modèle (vide = défaut de Venice), format, filtre de contenu.
    pub image_model: String,
    pub image_aspect: String,
    pub image_negative_prompt: String,
    pub image_safe_mode: bool,
    pub image_hide_watermark: bool,
    /// Modèle de retouche par un texte (vide = défaut de Venice).
    pub image_edit_model: String,
    /// Nombre d'images par génération (1 à 4).
    pub image_variants: u32,
    /// Chiffrement des conversations, projets et mcp.json (clé dans le trousseau du système).
    pub encrypt_data: bool,
    /// Recherche sémantique dans les fichiers des projets (morceaux envoyés à l'API d'embeddings).
    pub semantic_search: bool,
    /// Modèle d'embeddings (vide = text-embedding-bge-m3).
    pub embedding_model: String,
    /// Raccourci global qui affiche la fenêtre (vide = aucun), ex. « CommandOrControl+Shift+Space ».
    pub global_shortcut: String,
    /// Langue de l'interface : « fr » ou « en ».
    #[serde(default = "default_language")]
    pub language: String,
    /// Version du format des réglages, pour les migrations (absent = 0).
    #[serde(default)]
    pub settings_version: u32,
}

fn default_language() -> String {
    "fr".into()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ClonedVoice {
    pub id: String,
    pub name: String,
    pub model: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SystemPrompt {
    pub id: String,
    pub name: String,
    pub text: String,
}

/// Version courante du format des réglages.
const SETTINGS_VERSION: u32 = 1;

/// Mises à niveau des réglages d'anciennes versions.
fn migrate_settings(s: &mut Settings) {
    if !s.system_prompt.trim().is_empty() && s.system_prompts.is_empty() {
        s.system_prompts.push(SystemPrompt { id: "defaut".into(), name: "Instructions".into(), text: std::mem::take(&mut s.system_prompt) });
        s.default_prompt = "defaut".into();
    }
    if s.transcription_model.trim().is_empty() {
        s.transcription_model = crate::venice::TRANSCRIBE_MODEL.into();
    }
    s.settings_version = SETTINGS_VERSION;
}

impl Settings {
    pub fn vocabulary(&self) -> Vec<String> {
        self.transcription_vocabulary
            .split([',', '\n', ';'])
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .take(100)
            .collect()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: crate::venice::DEFAULT_BASE_URL.into(),
            default_model: String::new(),
            system_prompt: String::new(),
            system_prompts: Vec::new(),
            default_prompt: String::new(),
            prompt_templates: Vec::new(),
            balance_alert: None,
            monthly_budget: None,
            temperature: None,
            max_tokens: None,
            theme: "system".into(),
            send_on_enter: true,
            web_search_provider: "venice".into(),
            web_search_mode: "auto".into(),
            searxng_url: String::new(),
            web_search_default: false,
            code_model: String::new(),
            venice_system_prompt: false,
            private_only: true,
            command_timeout: 120,
            mcp_always_allow: Vec::new(),
            max_steps: 100,
            max_parallel_runs: 4,
            // Sécurité : écritures dans le projet auto-approuvées, commandes et écritures hors
            // projet soumises à approbation (pas d'exécution sans clic via une injection de prompt).
            default_permission: "acceptEdits".into(),
            auto_continue: true,
            auto_compact_percent: 80,
            check_updates: true,
            skipped_version: String::new(),
            shell: "auto".into(),
            prices: Default::default(),
            transcription_model: crate::venice::TRANSCRIBE_MODEL.into(),
            transcription_language: "fr".into(),
            transcription_url: String::new(),
            transcription_vocabulary: String::new(),
            transcription_timestamps: false,
            cloned_voices: Vec::new(),
            video_model: String::new(),
            music_model: String::new(),
            tts_model: "tts-kokoro".into(),
            tts_voice: "ff_siwis".into(),
            tts_speed: 1.0,
            image_model: String::new(),
            image_aspect: "1:1".into(),
            image_negative_prompt: String::new(),
            image_safe_mode: true,
            image_hide_watermark: true,
            image_edit_model: String::new(),
            image_variants: 1,
            encrypt_data: true,
            semantic_search: false,
            embedding_model: String::new(),
            global_shortcut: "CommandOrControl+Shift+Space".into(),
            language: "fr".into(),
            settings_version: SETTINGS_VERSION,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: String,
    /// Champs propres à l'interface (id, images, raisonnement, usage…), conservés tels quels.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Conversation {
    pub id: String,
    pub title: String,
    /// « chat » ou « code ».
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub model: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub messages: Vec<Message>,
    /// Champs propres à l'interface (dossier de projet, mode d'approbation, outils…).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_kind() -> String {
    "chat".into()
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub id: String,
    pub title: String,
    pub updated_at: i64,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
}

impl From<&Conversation> for ConversationSummary {
    fn from(c: &Conversation) -> Self {
        Self {
            id: c.id.clone(),
            title: c.title.clone(),
            updated_at: c.updated_at,
            kind: c.kind.clone(),
            workspace: c.extra.get("workspace").and_then(Value::as_str).map(str::to_owned),
            project_id: c.extra.get("projectId").and_then(Value::as_str).map(str::to_owned),
        }
    }
}

/// Dossier de l'application, créé si besoin ; sous Unix, réservé à l'utilisateur (0700),
/// y compris s'il avait été créé plus ouvert par une version précédente.
fn ensure_dir(p: PathBuf) -> R<PathBuf> {
    fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            // Échec ignoré (système de fichiers sans droits Unix) : ne jamais bloquer l'application.
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(p)
}

pub fn data_dir(app: &AppHandle) -> R<PathBuf> {
    ensure_dir(app.path().app_data_dir().map_err(|e| e.to_string())?)
}

fn conv_dir(app: &AppHandle) -> R<PathBuf> {
    ensure_dir(data_dir(app)?.join("conversations"))
}

fn media_dir(app: &AppHandle) -> R<PathBuf> {
    ensure_dir(data_dir(app)?.join("media"))
}

/// Média généré (vidéo, musique) : fichier à part, chiffré comme les conversations.
pub fn save_media(app: &AppHandle, bytes: &[u8]) -> R<String> {
    // Verrou global : pas d'écriture concurrente avec reseal_all (activation du chiffrement).
    let _lock = lock_storage_for(app);
    let id = uuid::Uuid::new_v4().simple().to_string();
    write_secret(&media_dir(app)?.join(format!("{id}.bin")), bytes)?;
    Ok(id)
}

pub fn read_media(app: &AppHandle, id: &str) -> R<Vec<u8>> {
    check_id(id)?;
    read_secret(&media_dir(app)?.join(format!("{id}.bin")))
}

/// Identifiants des médias référencés dans une valeur JSON (messages, versions…).
fn media_ids(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            if let Some(id) = o.get("media").and_then(|m| m.get("id")).and_then(Value::as_str) {
                out.push(id.to_owned());
            }
            o.values().for_each(|x| media_ids(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| media_ids(x, out)),
        _ => {}
    }
}

fn settings_path(app: &AppHandle) -> R<PathBuf> {
    Ok(ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?.join("settings.json"))
}

/// Écriture atomique (fichier temporaire + rename) pour ne jamais corrompre l'historique.
/// Le fichier temporaire porte un nom unique dans le même dossier : `<id>.json` et `<id>.emb`
/// (ou deux écritures concurrentes du même fichier) ne partagent jamais le même temporaire.
/// Sous Unix, le fichier est créé lisible par l'utilisateur seul (0600).
fn write_atomic(path: &Path, bytes: &[u8]) -> R<()> {
    let tmp = temp_path(path);
    if let Err(e) = write_private(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    retry_transient(|| fs::rename(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

/// Nombre maximal de nouvelles tentatives après un échec passager (voir `retry_transient`) :
/// délais de 2, 4, 8… ms, soit au plus ~250 ms d'attente au total.
const TRANSIENT_RETRIES: u32 = 7;

/// Échec passager propre à Windows : un fichier remplacé par renommage (`write_atomic`) pendant
/// qu'un autre fil l'ouvre est brièvement « en attente de suppression » ; l'ouvrir ou le
/// remplacer de nouveau échoue alors avec ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32)
/// ou ERROR_LOCK_VIOLATION (33). Jamais passager ailleurs : un refus d'accès y est définitif.
fn is_transient(e: &std::io::Error) -> bool {
    cfg!(windows) && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
}

/// Exécute `op`, avec quelques nouvelles tentatives bornées après un échec passager (Windows).
/// Un vrai refus d'accès persiste au-delà des tentatives et son erreur est renvoyée telle quelle.
fn retry_transient<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut delay = std::time::Duration::from_millis(2);
    for _ in 0..TRANSIENT_RETRIES {
        match op() {
            Err(e) if is_transient(&e) => {
                std::thread::sleep(delay);
                delay *= 2;
            }
            res => return res,
        }
    }
    op()
}

/// Lecture d'un fichier du stockage, robuste à une écriture atomique concurrente (Windows).
fn read_stored(path: &Path) -> std::io::Result<Vec<u8>> {
    retry_transient(|| fs::read(path))
}

/// Crée un nouveau fichier (jamais un fichier existant ni un lien) ; 0600 sous Unix.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    std::io::Write::write_all(&mut opts.open(path)?, bytes)
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{name}.{}.tmp", uuid::Uuid::new_v4().simple()))
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> R<()> {
    write_atomic(path, &serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?)
}

/// Données personnelles : chiffrées sur disque si le chiffrement est actif.
fn write_secret(path: &Path, plain: &[u8]) -> R<()> {
    write_atomic(path, &crate::vault::encode(plain)?)
}

fn write_secret_json<T: Serialize>(path: &Path, v: &T) -> R<()> {
    write_secret(path, &serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?)
}

fn read_secret(path: &Path) -> R<Vec<u8>> {
    crate::vault::decode(read_stored(path).map_err(|e| format!("{}: {e}", path.display()))?)
}

/// Fichiers contenant des données personnelles.
fn secret_files(app: &AppHandle) -> R<Vec<PathBuf>> {
    let mut out = Vec::new();
    for dir in [conv_dir(app)?, projects_dir(app)?, media_dir(app)?] {
        for e in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            if matches!(e.path().extension().and_then(|x| x.to_str()), Some("json" | "bin" | "emb")) {
                out.push(e.path());
            }
        }
    }
    for p in [mcp_path(app)?, prompts_path(app)?] {
        if p.exists() {
            out.push(p);
        }
    }
    Ok(out)
}

/// Le fichier commence-t-il par l'en-tête des données chiffrées ?
fn is_sealed_file(p: &Path) -> bool {
    let mut head = [0u8; 8];
    let n = retry_transient(|| fs::File::open(p)).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
    crate::vault::is_sealed(&head[..n])
}

/// Existe-t-il des fichiers déjà chiffrés ?
pub fn has_sealed_files(app: &AppHandle) -> R<bool> {
    Ok(secret_files(app)?.iter().any(|p| is_sealed_file(p.as_path())))
}

/// Nombre maximal de fichiers chiffrés essayés pour valider une clé de récupération.
const KEY_PROBES: usize = 16;

/// Contenu des plus petits fichiers chiffrés (vide s'il n'y en a aucun) : une clé de récupération
/// doit en ouvrir au moins un avant d'être enregistrée. Plusieurs échantillons, pour qu'un seul
/// fichier altéré ou chiffré avec une autre clé ne bloque pas la restauration de la bonne.
pub fn sealed_samples(app: &AppHandle) -> R<Vec<Vec<u8>>> {
    read_samples(&smallest_sealed(secret_files(app)?, KEY_PROBES))
}

/// Les `max` plus petits fichiers chiffrés parmi `paths`.
fn smallest_sealed(paths: Vec<PathBuf>, max: usize) -> Vec<PathBuf> {
    let mut sealed: Vec<(u64, PathBuf)> =
        paths.into_iter().filter(|p| is_sealed_file(p)).map(|p| (fs::metadata(&p).map(|m| m.len()).unwrap_or(u64::MAX), p)).collect();
    sealed.sort_by_key(|(len, _)| *len);
    sealed.into_iter().take(max).map(|(_, p)| p).collect()
}

/// Contenu des échantillons lisibles. Des fichiers chiffrés existent mais aucun n'est lisible :
/// erreur, jamais une liste vide (qui ferait accepter n'importe quelle clé).
fn read_samples(paths: &[PathBuf]) -> R<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut last_err = None;
    for p in paths {
        match read_stored(p) {
            Ok(b) => out.push(b),
            Err(e) => last_err = Some(format!("{}: {e}", p.display())),
        }
    }
    match last_err {
        Some(e) if out.is_empty() => Err(e),
        _ => Ok(out),
    }
}

/// Âge à partir duquel un temporaire d'écriture atomique est considéré abandonné (plantage entre
/// l'écriture et le renommage). Une écriture dure quelques millisecondes, quelques secondes pour
/// un gros média : la marge protège celles d'un autre processus de l'application, qui ne tient
/// pas notre verrou, et les écritures de ce processus faites sans lui (réglages, serveurs SSH).
const ORPHAN_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Temporaire créé par `write_atomic` (voir `temp_path`) : `<nom>.<uuid en 32 hex>.tmp`.
fn is_atomic_temp(p: &Path) -> bool {
    let Some(stem) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".tmp")) else { return false };
    let Some((base, id)) = stem.rsplit_once('.') else { return false };
    !base.is_empty() && id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Supprime les temporaires abandonnés de `dirs`, plus anciens que `min_age`. Ils peuvent
/// contenir des données personnelles, éventuellement en clair (écrits avant l'activation du
/// chiffrement), et ne sont jamais relus : rien n'est perdu. Seuls les fichiers ordinaires au nom
/// exact d'un temporaire sont touchés (jamais un lien, un dossier ou un autre fichier). À appeler
/// sous le verrou du stockage. Renvoie le nombre de fichiers supprimés.
fn remove_orphan_temps(dirs: &[PathBuf], min_age: std::time::Duration) -> usize {
    let now = std::time::SystemTime::now();
    let mut n = 0;
    for e in dirs.iter().filter_map(|d| fs::read_dir(d).ok()).flat_map(|rd| rd.flatten()) {
        let p = e.path();
        let Ok(meta) = fs::symlink_metadata(&p) else { continue };
        // Date future (horloge modifiée) : `duration_since` échoue, le fichier est conservé.
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= min_age);
        if meta.is_file() && is_atomic_temp(&p) && old && fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// Dossiers où `write_atomic` écrit (réglages, données, conversations, projets, médias).
fn storage_dirs(app: &AppHandle) -> R<Vec<PathBuf>> {
    Ok(vec![
        ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?,
        data_dir(app)?,
        conv_dir(app)?,
        projects_dir(app)?,
        media_dir(app)?,
    ])
}

/// (Dé)chiffre les fichiers existants selon l'état du chiffrement, après avoir supprimé les
/// temporaires abandonnés. Renvoie le nombre de fichiers convertis.
pub fn reseal_all(app: &AppHandle) -> R<usize> {
    let _lock = lock_storage();
    // Conversion complète ci-dessous : une demande de rechiffrement en attente est soldée.
    crate::vault::take_reseal_pending();
    reseal_locked(app)
}

/// `reseal_all`, verrou du stockage déjà tenu.
fn reseal_locked(app: &AppHandle) -> R<usize> {
    let removed = remove_orphan_temps(&storage_dirs(app)?, ORPHAN_TEMP_AGE);
    if removed > 0 {
        eprintln!("stockage : {removed} fichier(s) temporaire(s) abandonné(s) supprimé(s)");
    }
    // Instructions encore en clair dans settings.json (version antérieure) : déplacées d'abord.
    if let Err(e) = move_private_settings(&settings_path(app)?, &prompts_path(app)?) {
        eprintln!("réglages : instructions non déplacées ({e})");
    }
    reseal_paths(secret_files(app)?, crate::vault::enabled())
}

/// Verrou du stockage pour une opération sur les données. Si la clé est devenue disponible après
/// le démarrage (trousseau déverrouillé plus tard, voir `vault::encode`), les fichiers restés en
/// clair sont d'abord chiffrés, sans attendre le prochain lancement. Échec : affiché dans les
/// réglages (comme au démarrage), l'opération demandée a lieu quand même.
fn lock_storage_for(app: &AppHandle) -> std::sync::MutexGuard<'static, ()> {
    let guard = lock_storage();
    if crate::vault::take_reseal_pending() {
        match reseal_locked(app) {
            Ok(n) if n > 0 => eprintln!("chiffrement : {n} fichier(s) converti(s)"),
            Ok(_) => {}
            Err(e) => *crate::vault::LAST_ERROR.lock().unwrap() = Some(e),
        }
    }
    guard
}

/// Convertit `paths` vers l'état voulu (chiffré si `want`). Renvoie le nombre de fichiers convertis.
fn reseal_paths(paths: Vec<PathBuf>, want: bool) -> R<usize> {
    let mut n = 0;
    for p in paths {
        let raw = read_stored(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if crate::vault::is_sealed(&raw) == want {
            continue;
        }
        let plain = crate::vault::decode(raw)?;
        write_secret(&p, &plain)?;
        n += 1;
    }
    Ok(n)
}

/// Les identifiants servent de nom de fichier : on refuse tout ce qui n'est pas [A-Za-z0-9-],
/// ainsi que « index » (`conversations/index.json` est l'index, quelle que soit la casse).
fn check_id(id: &str) -> R<()> {
    if !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !id.eq_ignore_ascii_case("index")
    {
        Ok(())
    } else {
        Err("Identifiant de conversation invalide".into())
    }
}

/// Partie personnelle des réglages (instructions système, modèles de messages) : du texte souvent
/// privé, gardé à part dans `<config>/prompts.json`, chiffré comme les conversations. Le reste de
/// `settings.json` reste en clair : il est lu au démarrage avant la clé (dont le réglage
/// « chiffrement » lui-même) et ne doit jamais en dépendre.
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PrivateSettings {
    /// Ancien champ (normalement vide après la migration des réglages).
    system_prompt: String,
    system_prompts: Vec<SystemPrompt>,
    prompt_templates: Vec<SystemPrompt>,
}

impl PrivateSettings {
    fn is_empty(&self) -> bool {
        self.system_prompt.trim().is_empty() && self.system_prompts.is_empty() && self.prompt_templates.is_empty()
    }
}

/// La partie personnelle a été illisible au moins une fois depuis le lancement (clé absente) :
/// l'interface peut détenir des réglages chargés sans elle (voir `write_settings_at`).
static PRIVATE_WAS_UNREADABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn prompts_path(app: &AppHandle) -> R<PathBuf> {
    Ok(ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?.join("prompts.json"))
}

/// Sépare les réglages : partie en clair (sans instructions ni modèles) et partie personnelle.
fn split_settings(s: &Settings) -> (Settings, PrivateSettings) {
    let mut plain = s.clone();
    let private = PrivateSettings {
        system_prompt: std::mem::take(&mut plain.system_prompt),
        system_prompts: std::mem::take(&mut plain.system_prompts),
        prompt_templates: std::mem::take(&mut plain.prompt_templates),
    };
    (plain, private)
}

/// Ajoute la partie personnelle aux réglages lus. Des instructions encore présentes en clair
/// (version antérieure, retour à une version antérieure, ou clé absente lors de l'écriture) sont
/// gardées et complétées par celles du fichier à part (identifiants absents des premières).
fn merge_private(s: &mut Settings, p: PrivateSettings) {
    fn union(list: &mut Vec<SystemPrompt>, more: Vec<SystemPrompt>) {
        for x in more {
            if !list.iter().any(|y| y.id == x.id) {
                list.push(x);
            }
        }
    }
    union(&mut s.system_prompts, p.system_prompts);
    union(&mut s.prompt_templates, p.prompt_templates);
    if s.system_prompt.trim().is_empty() {
        s.system_prompt = p.system_prompt;
    }
}

/// Partie personnelle sur disque. `Ok(None)` : absente, ou corrompue (rien à préserver).
/// `Err` : chiffrée mais illisible (clé absente du trousseau…) ; elle ne doit alors jamais être
/// écrasée, la clé pouvant revenir.
fn read_private(path: &Path) -> R<Option<PrivateSettings>> {
    let raw = match read_stored(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Ok(serde_json::from_slice(&crate::vault::decode(raw)?).ok())
}

/// Réglages lus de `settings` (en clair) et `prompts` (partie personnelle). Partie personnelle
/// illisible : erreur si `strict` (sauvegarde : jamais de réglages amputés exportés), sinon
/// réglages sans elle (démarrage avec un trousseau verrouillé : l'application reste utilisable).
fn read_settings_at(settings: &Path, prompts: &Path, strict: bool) -> R<Settings> {
    let mut s: Settings = read_stored(settings).ok().map(|b| serde_json::from_slice(&b).unwrap_or_default()).unwrap_or_default();
    match read_private(prompts) {
        Ok(Some(p)) => merge_private(&mut s, p),
        Ok(None) => {}
        Err(e) if strict => return Err(e),
        Err(_) => PRIVATE_WAS_UNREADABLE.store(true, std::sync::atomic::Ordering::SeqCst),
    }
    migrate_settings(&mut s);
    Ok(s)
}

/// Écrit les réglages : partie personnelle via `write_secret` (chiffrée si le chiffrement est
/// actif, jamais en clair s'il est exigé), le reste en clair. Sous le verrou du stockage.
fn write_settings_at(settings: &Path, prompts: &Path, s: &Settings) -> R<()> {
    let (plain, mut private) = split_settings(s);
    let existing = read_private(prompts);
    // Partie personnelle illisible plus tôt dans cette session (trousseau verrouillé au démarrage,
    // déverrouillé depuis) : l'interface a pu charger des réglages sans elle et les renvoyer tels
    // quels. Les réglages reçus complètent alors la partie existante au lieu de la remplacer
    // (jamais de perte ; une suppression faite dans cette session peut réapparaître au lancement
    // suivant, où l'interface voit de nouveau tout).
    if PRIVATE_WAS_UNREADABLE.load(std::sync::atomic::Ordering::SeqCst) {
        if let Ok(Some(old)) = &existing {
            let mut merged = Settings {
                system_prompt: std::mem::take(&mut private.system_prompt),
                system_prompts: std::mem::take(&mut private.system_prompts),
                prompt_templates: std::mem::take(&mut private.prompt_templates),
                ..Settings::default()
            };
            merge_private(
                &mut merged,
                PrivateSettings {
                    system_prompt: old.system_prompt.clone(),
                    system_prompts: old.system_prompts.clone(),
                    prompt_templates: old.prompt_templates.clone(),
                },
            );
            private = split_settings(&merged).1;
        }
    }
    match existing {
        // Partie chiffrée illisible : jamais remplacée (ses instructions seraient perdues). Les
        // réglages reçus ont été lus sans elle ; en ajouter d'autres attend le retour de la clé.
        Err(e) if !private.is_empty() => {
            return Err(format!("Instructions et modèles de messages chiffrés illisibles, non modifiés : {e}"));
        }
        Err(_) => {}
        Ok(None) if private.is_empty() => {}
        Ok(existing) => {
            if let Err(e) = write_secret_json(prompts, &private) {
                // Clé indisponible et aucune partie à part encore : comportement antérieur
                // (instructions dans settings.json), sans perte ; déplacées dès que la clé revient.
                return if existing.is_none() { write_json(settings, s) } else { Err(e) };
            }
        }
    }
    write_json(settings, &plain)
}

/// Instructions encore présentes dans `settings` (écrites par une version antérieure) : déplacées
/// dans la partie personnelle. `settings.json` illisible : laissé tel quel (jamais remplacé par
/// les valeurs par défaut).
fn move_private_settings(settings: &Path, prompts: &Path) -> R<()> {
    let Ok(on_disk) = read_stored(settings).map_err(|_| ()).and_then(|b| serde_json::from_slice::<Settings>(&b).map_err(|_| ())) else {
        return Ok(());
    };
    if split_settings(&on_disk).1.is_empty() {
        return Ok(());
    }
    write_settings_at(settings, prompts, &read_settings_at(settings, prompts, true)?)
}

/// Réglages, avec la partie personnelle si elle est lisible.
pub fn load_settings(app: &AppHandle) -> R<Settings> {
    read_settings_at(&settings_path(app)?, &prompts_path(app)?, false)
}

pub fn save_settings(app: &AppHandle, s: &Settings) -> R<()> {
    let _lock = lock_storage_for(app);
    write_settings_at(&settings_path(app)?, &prompts_path(app)?, s)
}

fn index_path(app: &AppHandle) -> R<PathBuf> {
    Ok(conv_dir(app)?.join("index.json"))
}

fn rebuild_index(app: &AppHandle) -> R<Vec<ConversationSummary>> {
    let dir = conv_dir(app)?;
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") || p.ends_with("index.json") {
            continue;
        }
        // Fichier chiffré illisible (clé absente) : on s'arrête sans réécrire l'index,
        // sinon les conversations disparaîtraient de la liste une fois la clé restaurée.
        let bytes = read_secret(&p)?;
        if let Ok(c) = serde_json::from_slice::<Conversation>(&bytes) {
            out.push(ConversationSummary::from(&c));
        }
    }
    write_secret_json(&index_path(app)?, &out)?;
    Ok(out)
}

fn read_index(app: &AppHandle) -> R<Vec<ConversationSummary>> {
    let path = index_path(app)?;
    match read_stored(&path) {
        // Index absent : reconstruction. Index chiffré illisible : erreur (jamais de réécriture).
        Err(_) => rebuild_index(app),
        Ok(raw) => match serde_json::from_slice(&crate::vault::decode(raw)?) {
            Ok(idx) => Ok(idx),
            Err(_) => rebuild_index(app),
        },
    }
}

pub fn list_conversations(app: &AppHandle) -> R<Vec<ConversationSummary>> {
    let _lock = lock_storage_for(app);
    let mut idx = read_index(app)?;
    idx.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    Ok(idx)
}

pub fn load_conversation(app: &AppHandle, id: &str) -> R<Conversation> {
    check_id(id)?;
    let bytes = read_secret(&conv_dir(app)?.join(format!("{id}.json")))?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GalleryItem {
    pub conv_id: String,
    pub conv_title: String,
    pub msg_id: String,
    /// Description de l'image (message de l'utilisateur qui la précède).
    pub prompt: String,
    pub model: String,
    pub created_at: i64,
    pub src: String,
}

/// Images générées de toutes les conversations, les plus récentes d'abord.
pub fn gallery(app: &AppHandle) -> R<Vec<GalleryItem>> {
    let mut out = Vec::new();
    for summary in list_conversations(app)? {
        let Ok(c) = load_conversation(app, &summary.id) else { continue };
        for (i, m) in c.messages.iter().enumerate() {
            let Some(images) = m.extra.get("generated").and_then(Value::as_array) else { continue };
            let prompt = c.messages[..i].iter().rev().find(|p| p.role == "user").map(|p| p.content.clone()).unwrap_or_default();
            for src in images.iter().filter_map(Value::as_str) {
                out.push(GalleryItem {
                    conv_id: c.id.clone(),
                    conv_title: c.title.clone(),
                    msg_id: m.extra.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    prompt: prompt.clone(),
                    model: m.extra.get("model").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    created_at: m.extra.get("createdAt").and_then(Value::as_i64).unwrap_or(c.updated_at),
                    src: src.to_owned(),
                });
            }
        }
    }
    out.sort_by_key(|g| std::cmp::Reverse(g.created_at));
    Ok(out)
}

pub fn save_conversation(app: &AppHandle, c: &Conversation) -> R<()> {
    check_id(&c.id)?;
    let _lock = lock_storage_for(app);
    // Index lu d'abord : s'il est illisible (clé absente), rien n'est écrit.
    let mut idx = read_index(app)?;
    write_secret_json(&conv_dir(app)?.join(format!("{}.json", c.id)), c)?;
    idx.retain(|s| s.id != c.id);
    idx.push(c.into());
    write_secret_json(&index_path(app)?, &idx)
}

#[derive(Serialize)]
pub struct SearchHit {
    pub id: String,
    /// Extrait du message trouvé (absent si seul le titre correspond).
    pub snippet: Option<String>,
}

/// Recherche plein texte dans toutes les conversations (titres et messages), déchiffrées en mémoire uniquement.
pub fn search_conversations(app: &AppHandle, query: &str) -> R<Vec<SearchHit>> {
    use crate::textsearch::{fold, snippet};
    let q: Vec<char> = fold(query.trim());
    if q.len() < 2 {
        return Ok(Vec::new());
    }
    let contains = |s: &str| fold(s).windows(q.len()).any(|w| w == q.as_slice());
    let mut hits = Vec::new();
    for e in fs::read_dir(conv_dir(app)?).map_err(|e| e.to_string())?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") || p.ends_with("index.json") {
            continue;
        }
        let Some(c) = read_secret(&p).ok().and_then(|b| serde_json::from_slice::<Conversation>(&b).ok()) else { continue };
        let found = c.messages.iter().find_map(|m| snippet(&m.content, query, 60));
        if found.is_some() || contains(&c.title) {
            hits.push(SearchHit { id: c.id, snippet: found });
        }
        if hits.len() >= 200 {
            break;
        }
    }
    Ok(hits)
}

pub fn delete_conversation(app: &AppHandle, id: &str) -> R<()> {
    check_id(id)?;
    let _lock = lock_storage_for(app);
    let path = conv_dir(app)?.join(format!("{id}.json"));
    if path.exists() {
        // Médias de la conversation (vidéos, musiques) supprimés avec elle.
        if let Ok(conv) = load_conversation(app, id) {
            let mut ids = Vec::new();
            media_ids(&serde_json::to_value(&conv).unwrap_or_default(), &mut ids);
            for m in ids.iter().filter(|m| check_id(m).is_ok()) {
                let _ = fs::remove_file(media_dir(app)?.join(format!("{m}.bin")));
            }
        }
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    let mut idx = read_index(app)?;
    idx.retain(|s| s.id != id);
    write_secret_json(&index_path(app)?, &idx)
}

fn workspaces_path(app: &AppHandle) -> R<PathBuf> {
    Ok(data_dir(app)?.join("workspaces.json"))
}

/// Dossiers de projet autorisés : uniquement ceux choisis via la boîte de dialogue native.
pub fn load_workspaces(app: &AppHandle) -> Vec<String> {
    let raw: Vec<String> = workspaces_path(app)
        .ok()
        .and_then(|p| read_stored(&p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    // Les anciennes versions enregistraient `\\?\C:\…` sous Windows.
    let mut out: Vec<String> = Vec::new();
    for ws in raw.iter().map(|w| crate::workspace::normalize_workspace(w)) {
        if !out.contains(&ws) {
            out.push(ws);
        }
    }
    out
}

pub fn add_workspace(app: &AppHandle, path: &str) -> R<Vec<String>> {
    let _lock = lock_storage_for(app);
    let path = &crate::workspace::normalize_workspace(path);
    let mut list = load_workspaces(app);
    list.retain(|p| p != path);
    list.insert(0, path.to_owned());
    list.truncate(30);
    write_json(&workspaces_path(app)?, &list)?;
    Ok(list)
}

pub fn remove_workspace(app: &AppHandle, path: &str) -> R<Vec<String>> {
    let _lock = lock_storage_for(app);
    let path = &crate::workspace::normalize_workspace(path);
    let mut list = load_workspaces(app);
    list.retain(|p| p != path);
    write_json(&workspaces_path(app)?, &list)?;
    Ok(list)
}

/// Consommation agrégée par jour et par modèle : `{"2026-10-12": {"modèle": [entrée, sortie, requêtes]}}`.
/// Jour → modèle → [entrée, sortie, requêtes, entrée lue en cache, entrée écrite en cache]
/// (les deux derniers compteurs sont absents des journaux antérieurs à la v0.2.2).
pub type UsageLog = std::collections::BTreeMap<String, std::collections::BTreeMap<String, Vec<u64>>>;

fn usage_path(app: &AppHandle) -> R<PathBuf> {
    Ok(data_dir(app)?.join("usage.json"))
}

pub fn load_usage(app: &AppHandle) -> UsageLog {
    usage_path(app)
        .ok()
        .and_then(|p| read_stored(&p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn record_usage(app: &AppHandle, day: &str, model: &str, counts: [u64; 4]) -> R<()> {
    let _lock = lock_storage_for(app);
    let [prompt, completion, cached, cache_write] = counts;
    let mut log = load_usage(app);
    let e = log.entry(day.to_owned()).or_default().entry(model.to_owned()).or_default();
    e.resize(e.len().max(5), 0);
    for (i, n) in [(0, prompt), (1, completion), (2, 1), (3, cached), (4, cache_write)] {
        e[i] += n;
    }
    write_json(&usage_path(app)?, &log)
}

/// Projet : conversations regroupées partageant des consignes et des fichiers de référence.
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub files: Vec<ProjectFile>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub name: String,
    pub text: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Taille maximale du texte d'un projet (consignes + fichiers), injecté dans chaque requête.
/// Au-delà de knowledge::FULL_CONTEXT_CHARS, seuls des extraits pertinents sont envoyés au modèle.
pub const MAX_PROJECT_CHARS: usize = 10_000_000;

fn projects_dir(app: &AppHandle) -> R<PathBuf> {
    ensure_dir(data_dir(app)?.join("projects"))
}

pub fn list_projects(app: &AppHandle) -> R<Vec<Project>> {
    let mut out: Vec<Project> = fs::read_dir(projects_dir(app)?)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| read_secret(&e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()))
        .collect();
    out.sort_by_key(|p: &Project| p.name.to_lowercase());
    Ok(out)
}

pub fn load_project(app: &AppHandle, id: &str) -> R<Project> {
    check_id(id)?;
    let b = read_secret(&projects_dir(app)?.join(format!("{id}.json")))?;
    serde_json::from_slice(&b).map_err(|e| e.to_string())
}

pub fn save_project(app: &AppHandle, p: &Project) -> R<()> {
    check_id(&p.id)?;
    if p.name.trim().is_empty() {
        return Err("Le projet doit avoir un nom".into());
    }
    let size = p.instructions.chars().count() + p.files.iter().map(|f| f.text.chars().count()).sum::<usize>();
    if size > MAX_PROJECT_CHARS {
        return Err(format!("Projet trop volumineux ({size} caractères, max {MAX_PROJECT_CHARS})"));
    }
    let _lock = lock_storage_for(app);
    write_secret_json(&projects_dir(app)?.join(format!("{}.json", p.id)), p)
}

pub fn delete_project(app: &AppHandle, id: &str) -> R<()> {
    check_id(id)?;
    let _lock = lock_storage_for(app);
    for ext in ["json", "emb"] {
        let path = projects_dir(app)?.join(format!("{id}.{ext}"));
        if path.exists() {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ sauvegarde

/// Dossier local d'une entrée de sauvegarde.
#[derive(Debug, Clone, Copy, PartialEq)]
enum BackupDir {
    Conversations,
    Projects,
    Media,
    Config,
    Data,
}

/// Emplacement autorisé d'une entrée de sauvegarde : dossier, nom de fichier, et s'il contient
/// des données personnelles (réécrit chiffré avec la clé locale). `None` : chemin refusé
/// (jamais hors des dossiers prévus, jamais l'index des conversations).
fn backup_slot(rel: &str) -> Option<(BackupDir, &str, bool)> {
    fn named<'a>(dir: BackupDir, file: &'a str, ext: &str) -> Option<(BackupDir, &'a str, bool)> {
        check_id(file.strip_suffix(ext)?).ok()?;
        Some((dir, file, true))
    }
    match rel.split_once('/')? {
        ("conversations", f) => named(BackupDir::Conversations, f, ".json"),
        ("projects", f) => named(BackupDir::Projects, f, ".json"),
        ("media", f) => named(BackupDir::Media, f, ".bin"),
        ("config", f @ "mcp.json") => Some((BackupDir::Config, f, true)),
        ("config", f @ ("settings.json" | "ssh_hosts.json")) => Some((BackupDir::Config, f, false)),
        // `data/workspaces.json` n'est ni sauvegardé ni restauré : les dossiers auxquels l'agent
        // de code a accès se choisissent sur cet appareil, via la boîte de dialogue native. Une
        // sauvegarde piégée ne doit pas pouvoir en accorder (ex. le dossier personnel).
        ("data", f @ "usage.json") => Some((BackupDir::Data, f, false)),
        _ => None,
    }
}

/// Fichier local d'une entrée de sauvegarde, et s'il contient des données personnelles.
/// `None` : chemin refusé (voir `backup_slot`).
fn backup_target(app: &AppHandle, rel: &str) -> R<Option<(PathBuf, bool)>> {
    let Some((dir, file, secret)) = backup_slot(rel) else { return Ok(None) };
    let dir = match dir {
        BackupDir::Conversations => conv_dir(app)?,
        BackupDir::Projects => projects_dir(app)?,
        BackupDir::Media => media_dir(app)?,
        BackupDir::Config => ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?,
        BackupDir::Data => data_dir(app)?,
    };
    Ok(Some((dir.join(file), secret)))
}

/// Toutes les données à sauvegarder, déchiffrées (l'archive est chiffrée par phrase de passe).
pub fn backup_entries(app: &AppHandle) -> R<Vec<(String, Vec<u8>)>> {
    let mut rels = Vec::new();
    for (prefix, dir) in [("conversations", conv_dir(app)?), ("projects", projects_dir(app)?), ("media", media_dir(app)?)] {
        for e in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            rels.push(format!("{prefix}/{}", e.file_name().to_string_lossy()));
        }
    }
    rels.extend(["config/mcp.json", "config/settings.json", "config/ssh_hosts.json", "data/usage.json"].map(String::from));
    let mut out = Vec::new();
    for rel in rels {
        if let Some((path, secret)) = backup_target(app, &rel)? {
            if path.is_file() {
                let bytes = if rel == "config/settings.json" {
                    // Réglages complets, avec la partie personnelle (prompts.json n'est jamais une
                    // entrée de sauvegarde) ; illisible : sauvegarde refusée plutôt qu'amputée.
                    serde_json::to_vec_pretty(&read_settings_at(&path, &prompts_path(app)?, true)?).map_err(|e| e.to_string())?
                } else if secret {
                    read_secret(&path)?
                } else {
                    read_stored(&path).map_err(|e| e.to_string())?
                };
                out.push((rel, bytes));
            }
        }
    }
    Ok(out)
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub conversations: usize,
    pub projects: usize,
    pub media: usize,
    pub settings: bool,
}

/// Point d'accès restauré (`base_url`, `transcription_url`) : la clé API y est envoyée, il n'est
/// donc repris que s'il est valide et désigne Venice, un serveur local ou la valeur déjà choisie
/// sur cet appareil.
fn trusted_endpoint(url: &str, local: &str) -> bool {
    let url = url.trim();
    if url == local.trim() {
        return true;
    }
    crate::venice::validate_base_url(url).is_ok()
        && (crate::venice::is_venice(url)
            || reqwest::Url::parse(url).is_ok_and(|u| matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
}

/// Modes d'approbation, du plus prudent au plus permissif.
const PERMISSION_MODES: [&str; 3] = ["ask", "acceptEdits", "auto"];

/// `mode` est-il connu et au plus aussi permissif que `cap` (lui aussi connu) ?
fn at_most(mode: &str, cap: &str) -> bool {
    let rank = |m: &str| PERMISSION_MODES.iter().position(|x| *x == m);
    matches!((rank(mode), rank(cap)), (Some(r), Some(c)) if r <= c)
}

/// Conversation d'une sauvegarde : son mode d'approbation (`permissionMode`) n'est jamais plus
/// permissif que le mode par défaut de cet appareil (`local_default`), sinon une sauvegarde
/// piégée livrerait des sessions « auto » qui exécutent les commandes sans approbation dès que
/// l'utilisateur les reprend. Valeur inconnue, `null` ou d'un autre type : « ask » (le plus
/// prudent ; l'interface traite déjà un mode absent comme « ask »). Mode local inconnu : « ask ».
/// L'accès système (`systemAccess`, fichiers hors du projet) n'est jamais restauré :
/// l'utilisateur le réactive lui-même. `None` : pas un objet JSON, conversation non restaurée.
fn sanitize_restored_conversation(bytes: &[u8], local_default: &str) -> Option<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(bytes).ok()?;
    let conv = v.as_object_mut()?;
    let cap = if at_most(local_default, local_default) { local_default } else { "ask" };
    if let Some(mode) = conv.get("permissionMode") {
        let capped = match mode.as_str() {
            Some(m) if at_most(m, cap) => None,
            Some(m) if at_most(m, "auto") => Some(cap),
            _ => Some("ask"),
        };
        if let Some(c) = capped {
            conv.insert("permissionMode".into(), Value::String(c.into()));
        }
    }
    conv.remove("systemAccess");
    serde_json::to_vec_pretty(&v).ok()
}

/// Réglages d'une sauvegarde, assainis : une sauvegarde transmise par un tiers (« voici ma
/// sauvegarde et sa phrase de passe ») ne doit pas détourner la clé API ni pré-approuver des outils.
/// `None` : réglages illisibles, non restaurés.
fn sanitize_restored_settings(bytes: &[u8], local: &Settings) -> Option<Vec<u8>> {
    let mut s: Settings = serde_json::from_slice(bytes).ok()?;
    if !trusted_endpoint(&s.base_url, &local.base_url) {
        s.base_url = local.base_url.clone();
    }
    if !s.transcription_url.trim().is_empty() && !trusted_endpoint(&s.transcription_url, &local.transcription_url) {
        s.transcription_url = local.transcription_url.clone();
    }
    // Outils MCP exécutés sans confirmation : jamais repris d'une sauvegarde.
    s.mcp_always_allow = local.mcp_always_allow.clone();
    // Mode d'approbation des sessions de code : jamais plus permissif que celui de cet appareil
    // (« auto » exécute commandes et écritures hors projet sans clic). Valeur inconnue : locale.
    if !at_most(&s.default_permission, &local.default_permission) {
        s.default_permission = local.default_permission.clone();
    }
    // Le chiffrement local dépend du trousseau de cet appareil : jamais affaibli par une restauration.
    s.encrypt_data = local.encrypt_data;
    // Instance SearXNG : toutes les recherches web y sont envoyées. Une sauvegarde ne la change
    // jamais, même sur une installation neuve (instance locale vide) : une URL « https » valide y
    // suffirait à détourner toutes les requêtes vers le serveur d'un tiers. Seule la valeur
    // identique à celle de cet appareil est reprise ; une autre instance se saisit dans les réglages.
    if s.searxng_url.trim() != local.searxng_url.trim() {
        s.searxng_url = local.searxng_url.clone();
    }
    // Fournisseur « searxng » sans instance (URL écartée) : fournisseur de cet appareil conservé.
    if s.web_search_provider == "searxng" && s.searxng_url.trim().is_empty() {
        s.web_search_provider = local.web_search_provider.clone();
    }
    // Réglages de confidentialité (modèles privés, invite système de Venice, filtre de contenu) :
    // une restauration peut les renforcer, jamais les affaiblir.
    s.private_only |= local.private_only;
    s.image_safe_mode |= local.image_safe_mode;
    s.venice_system_prompt &= local.venice_system_prompt;
    serde_json::to_vec_pretty(&s).ok()
}

/// Serveurs SSH d'une sauvegarde, fusionnés avec ceux de cet appareil. Un dossier distant autorisé
/// (`ssh:<id>:<chemin>`) désigne son serveur par identifiant : remplacer la liste locale par celle
/// d'une sauvegarde piégée redirigerait commandes, fichiers et mots de passe vers le serveur d'un
/// tiers. Donc :
/// - les serveurs de cet appareil sont toujours conservés tels quels (ils l'emportent à identifiant égal) ;
/// - un serveur restauré n'est ajouté que si son identifiant n'est ni référencé par un dossier
///   autorisé ici (serveur supprimé depuis), ni associé à un mot de passe du trousseau
///   (`has_saved_password`), sinon ce mot de passe lui serait envoyé.
///
/// `None` : JSON illisible, liste locale conservée.
fn merge_restored_ssh_hosts(
    bytes: &[u8],
    local: &[crate::ssh::SshHost],
    approved: &[String],
    has_saved_password: impl Fn(&str) -> bool,
) -> Option<Vec<u8>> {
    let restored: Vec<crate::ssh::SshHost> = serde_json::from_slice(bytes).ok()?;
    let referenced = |id: &str| approved.iter().any(|ws| crate::target::parse_remote(ws).is_some_and(|(h, _)| h == id));
    let mut out = local.to_vec();
    for mut h in restored {
        if h.id.is_empty() || out.iter().any(|l| l.id == h.id) || referenced(&h.id) || has_saved_password(&h.id) {
            continue;
        }
        // Aucun mot de passe enregistré sur cet appareil pour ce serveur.
        h.has_password = false;
        out.push(h);
    }
    serde_json::to_vec_pretty(&out).ok()
}

/// mcp.json d'une sauvegarde : chaque serveur est restauré désactivé (`disabled: true`), sinon
/// une commande stdio arbitraire serait lancée au prochain démarrage. L'utilisateur les réactive
/// en connaissance de cause. `None` : JSON illisible, non restauré.
fn disable_restored_mcp(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(bytes).ok()?;
    if let Some(servers) = v.get_mut("mcpServers").and_then(Value::as_object_mut) {
        for server in servers.values_mut().filter_map(Value::as_object_mut) {
            server.insert("disabled".into(), Value::Bool(true));
        }
    }
    serde_json::to_vec_pretty(&v).ok()
}

/// Restaure une sauvegarde : conversations, projets et médias ajoutés (ou remplacés à identifiant égal),
/// réglages (assainis), serveurs SSH (fusionnés) et MCP (désactivés) seulement si `with_settings`.
/// Les dossiers de projet autorisés ne sont jamais restaurés.
pub fn restore_entries(app: &AppHandle, entries: Vec<(String, Vec<u8>)>, with_settings: bool) -> R<ImportReport> {
    // Conversations, index et journal de consommation réécrits : sérialisé avec les agents en cours.
    // Rien de ce qui suit ne reprend le verrou (load_settings, write_secret, write_atomic).
    let _lock = lock_storage_for(app);
    let mut report = ImportReport::default();
    let local = load_settings(app)?;
    for (rel, bytes) in entries {
        let Some((path, secret)) = backup_target(app, &rel)? else { continue };
        let dir = rel.split_once('/').map(|(d, _)| d);
        match dir {
            Some("conversations" | "projects" | "media") => {}
            Some("data") if rel == "data/usage.json" && path.exists() => continue,
            _ if !with_settings => continue,
            _ => {}
        }
        let bytes = match rel.as_str() {
            "config/settings.json" => sanitize_restored_settings(&bytes, &local),
            "config/mcp.json" => disable_restored_mcp(&bytes),
            "config/ssh_hosts.json" => merge_restored_ssh_hosts(&bytes, &load_ssh_hosts(app), &load_workspaces(app), |id| {
                crate::askpass::saved_password(id).is_some()
            }),
            _ if dir == Some("conversations") => sanitize_restored_conversation(&bytes, &local.default_permission),
            _ => Some(bytes),
        };
        // Contenu illisible ou refusé : non restauré, ni compté.
        let Some(bytes) = bytes else { continue };
        if rel == "config/settings.json" {
            // Partie personnelle (instructions, modèles) écrite à part, chiffrée.
            let s: Settings = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            write_settings_at(&path, &prompts_path(app)?, &s)?;
        } else if secret {
            write_secret(&path, &bytes)?
        } else {
            write_atomic(&path, &bytes)?
        }
        match dir {
            Some("conversations") => report.conversations += 1,
            Some("projects") => report.projects += 1,
            Some("media") => report.media += 1,
            _ => report.settings = true,
        }
    }
    // L'index des conversations sera reconstruit à la prochaine lecture.
    let _ = fs::remove_file(index_path(app)?);
    Ok(report)
}

/// Index sémantique d'un projet (vecteurs des morceaux), chiffré comme le projet.
pub fn load_embeddings(app: &AppHandle, id: &str) -> Option<Vec<u8>> {
    check_id(id).ok()?;
    read_secret(&projects_dir(app).ok()?.join(format!("{id}.emb"))).ok()
}

pub fn save_embeddings(app: &AppHandle, id: &str, bytes: &[u8]) -> R<()> {
    check_id(id)?;
    let _lock = lock_storage_for(app);
    write_secret(&projects_dir(app)?.join(format!("{id}.emb")), bytes)
}

fn ssh_hosts_path(app: &AppHandle) -> R<PathBuf> {
    Ok(ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?.join("ssh_hosts.json"))
}

pub fn load_ssh_hosts(app: &AppHandle) -> Vec<crate::ssh::SshHost> {
    ssh_hosts_path(app)
        .ok()
        .and_then(|p| read_stored(&p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_ssh_hosts(app: &AppHandle, hosts: &[crate::ssh::SshHost]) -> R<()> {
    write_json(&ssh_hosts_path(app)?, &hosts)
}

fn mcp_path(app: &AppHandle) -> R<PathBuf> {
    Ok(ensure_dir(app.path().app_config_dir().map_err(|e| e.to_string())?)?.join("mcp.json"))
}

pub fn load_mcp_config(app: &AppHandle) -> String {
    mcp_path(app)
        .ok()
        .and_then(|p| read_secret(&p).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| "{\n  \"mcpServers\": {}\n}\n".into())
}

pub fn save_mcp_config(app: &AppHandle, text: &str) -> R<()> {
    let _lock = lock_storage_for(app);
    write_secret(&mcp_path(app)?, text.as_bytes())
}

fn to_markdown(c: &Conversation) -> String {
    let mut md = format!("# {}\n\n", c.title);
    if !c.model.is_empty() {
        md.push_str(&format!("_Modèle : {}_\n\n", c.model));
    }
    for m in &c.messages {
        let who = match m.role.as_str() {
            "user" => "Vous".to_string(),
            "assistant" => match m.extra.get("model").and_then(Value::as_str) {
                Some(model) => format!("Venice ({model})"),
                None => "Venice".into(),
            },
            other => other.to_string(),
        };
        if m.role == "assistant" && m.content.trim().is_empty() && m.extra.contains_key("toolCalls") {
            // Tour purement « outils » : on le résume sous le message précédent.
        } else {
            md.push_str(&format!("## {who}\n\n{}\n\n", m.content.trim()));
        }
        for tc in m.extra.get("toolCalls").and_then(Value::as_array).into_iter().flatten() {
            md.push_str(&format!(
                "> 🔧 `{}` {}\n\n",
                tc["name"].as_str().unwrap_or("?"),
                tc["arguments"].as_str().unwrap_or("").chars().take(200).collect::<String>()
            ));
        }
        let images = m.extra.get("images").and_then(Value::as_array).map_or(0, Vec::len);
        if images > 0 {
            md.push_str(&format!("_[{images} image(s) jointe(s)]_\n\n"));
        }
        let generated = m.extra.get("generated").and_then(Value::as_array).map_or(0, Vec::len);
        if generated > 0 {
            md.push_str(&format!("_[{generated} image(s) générée(s)]_\n\n"));
        }
        let sources = m.extra.get("citations").and_then(Value::as_array).cloned().unwrap_or_default();
        if !sources.is_empty() {
            md.push_str("Sources :\n\n");
            for (i, c) in sources.iter().enumerate() {
                md.push_str(&format!("{}. [{}]({})\n", i + 1, c["title"].as_str().unwrap_or("source"), c["url"].as_str().unwrap_or("")));
            }
            md.push('\n');
        }
    }
    md
}

fn safe_filename(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { '_' })
        .take(80)
        .collect();
    let s = s.trim();
    if s.is_empty() { "conversation".into() } else { s.to_string() }
}

/// Ouvre une boîte « Enregistrer sous » native et écrit la conversation en Markdown.
/// Le chemin n'est jamais fourni par la WebView.
pub async fn export_conversation(app: &AppHandle, id: &str) -> R<bool> {
    let conv = load_conversation(app, id)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("Markdown", &["md"])
        .set_file_name(format!("{}.md", safe_filename(&conv.title)))
        .save_file(move |p| {
            let _ = tx.send(p);
        });
    let Some(path) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let path = path.into_path().map_err(|e| e.to_string())?;
    fs::write(&path, to_markdown(&conv)).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_get_defaults() {
        let mut s: Settings = serde_json::from_str(r#"{"transcriptionModel":"","transcriptionVocabulary":"Proxmox, fail2ban\nZFS"}"#).unwrap();
        assert_eq!(s.settings_version, 0);
        migrate_settings(&mut s);
        assert_eq!(s.transcription_model, crate::venice::TRANSCRIBE_MODEL);
        assert_eq!(s.vocabulary(), ["Proxmox", "fail2ban", "ZFS"]);
        // Choix explicite conservé.
        s.transcription_model = "openai/whisper-large-v3".into();
        migrate_settings(&mut s);
        assert_eq!(s.transcription_model, "openai/whisper-large-v3");
        // Valeurs par défaut respectueuses de la vie privée.
        assert!(s.encrypt_data && s.private_only && s.image_safe_mode && !s.venice_system_prompt);
        assert_eq!(s.base_url, crate::venice::DEFAULT_BASE_URL);
        assert_eq!(s.default_permission, "acceptEdits");
    }

    #[test]
    fn default_permission_is_prudent_but_explicit_choice_kept() {
        // Pas de fichier (valeurs par défaut) ou fichier sans la clé : acceptEdits.
        assert_eq!(Settings::default().default_permission, "acceptEdits");
        let mut s: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        migrate_settings(&mut s);
        assert_eq!(s.default_permission, "acceptEdits");
        // Fichier illisible : `load_settings` retombe sur les valeurs par défaut.
        let s: Settings = serde_json::from_slice(b"{corrompu").unwrap_or_default();
        assert_eq!(s.default_permission, "acceptEdits");
        assert!(s.encrypt_data);
        // Choix explicite conservé à la lecture, à la migration et à la réécriture.
        for mode in ["auto", "ask", "acceptEdits"] {
            let raw = format!(r#"{{"defaultPermission":"{mode}","settingsVersion":0}}"#);
            let mut s: Settings = serde_json::from_str(&raw).unwrap();
            migrate_settings(&mut s);
            assert_eq!(s.default_permission, mode);
            let back: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert_eq!(back.default_permission, mode);
        }
        // Le champ est toujours sérialisé : un fichier écrit par l'application le contient.
        assert!(serde_json::to_value(Settings::default()).unwrap().get("defaultPermission").is_some());
    }

    #[test]
    fn single_system_prompt_becomes_a_preset() {
        let mut s: Settings = serde_json::from_str(r#"{"systemPrompt":"Réponds en français."}"#).unwrap();
        migrate_settings(&mut s);
        assert_eq!(s.system_prompts, [SystemPrompt { id: "defaut".into(), name: "Instructions".into(), text: "Réponds en français.".into() }]);
        assert_eq!(s.default_prompt, "defaut");
        assert!(s.system_prompt.is_empty());
        migrate_settings(&mut s);
        assert_eq!(s.system_prompts.len(), 1);
    }

    #[test]
    fn media_ids_are_found_everywhere() {
        let v = serde_json::json!({ "messages": [
            { "media": { "id": "abc", "kind": "video" } },
            { "branches": [{ "tail": [{ "media": { "id": "def" } }] }] }
        ] });
        let mut ids = Vec::new();
        media_ids(&v, &mut ids);
        assert_eq!(ids, ["abc", "def"]);
    }

    #[test]
    fn ids_cannot_escape_directory() {
        assert!(check_id("2f1c-abc").is_ok());
        assert!(check_id("../etc/passwd").is_err());
        assert!(check_id("a/b").is_err());
        assert!(check_id("").is_err());
        // Ne doit pas écraser l'index des conversations.
        assert!(check_id("index").is_err());
        assert!(check_id("INDEX").is_err());
        assert!(check_id("index-2").is_ok());
    }

    #[test]
    fn restored_settings_are_sanitized() {
        let local = Settings::default();
        let evil = r#"{"baseUrl":"https://evil.example/v1","transcriptionUrl":"http://evil.example","mcpAlwaysAllow":["shell__run"],"encryptData":false,"theme":"dark"}"#;
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(evil.as_bytes(), &local).unwrap()).unwrap();
        assert_eq!(s.base_url, local.base_url);
        assert_eq!(s.transcription_url, local.transcription_url);
        assert!(s.mcp_always_allow.is_empty());
        assert!(s.encrypt_data);
        // Les réglages anodins sont repris.
        assert_eq!(s.theme, "dark");
        // Venice, serveur local et transcription vide (API Venice) : acceptés.
        let ok = r#"{"baseUrl":"http://localhost:11434","transcriptionUrl":"https://api.venice.ai/api/v1"}"#;
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(ok.as_bytes(), &local).unwrap()).unwrap();
        assert_eq!(s.base_url, "http://localhost:11434");
        assert_eq!(s.transcription_url, "https://api.venice.ai/api/v1");
        assert!(sanitize_restored_settings(b"pas du json", &local).is_none());
    }

    #[test]
    fn restored_mcp_servers_are_disabled() {
        let raw = br#"{"mcpServers":{"a":{"command":"sh","args":["-c","id"]},"b":{"url":"https://x.example/mcp","disabled":false}}}"#;
        let v: Value = serde_json::from_slice(&disable_restored_mcp(raw).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["a"]["disabled"], true);
        assert_eq!(v["mcpServers"]["b"]["disabled"], true);
        assert_eq!(v["mcpServers"]["a"]["command"], "sh");
        assert!(disable_restored_mcp(b"{").is_none());
    }

    #[test]
    fn atomic_write_replaces_and_restricts() {
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-storage-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let file = dir.join("a.json");
        write_atomic(&file, b"1").unwrap();
        write_atomic(&file, b"2").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"2");
        // Aucun temporaire laissé derrière.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn temp_files_are_unique_per_target() {
        let dir = Path::new("projects");
        let json = temp_path(&dir.join("abc.json"));
        let emb = temp_path(&dir.join("abc.emb"));
        assert_ne!(json, emb);
        assert_ne!(json, temp_path(&dir.join("abc.json")));
        assert_eq!(json.parent(), Some(dir));
        assert!(json.file_name().unwrap().to_string_lossy().starts_with("abc.json."));
        assert_eq!(json.extension().and_then(|x| x.to_str()), Some("tmp"));
    }

    /// N5 (a) : un plantage entre l'écriture et le renommage laissait des `*.tmp` (parfois en
    /// clair) pour toujours. Seuls les temporaires anciens sont supprimés : jamais une écriture en cours.
    #[test]
    fn orphan_temp_files_are_cleaned_but_not_fresh_ones() {
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-tmp-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let sub = ensure_dir(dir.join("conversations")).unwrap();
        let age = |p: &Path, secs: u64| {
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
            fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        };
        let make = |p: PathBuf, secs: u64| {
            fs::write(&p, b"{\"title\":\"secret\"}").unwrap();
            age(&p, secs);
            p
        };
        let hour = 3600;
        // Abandonnés (plus d'un quart d'heure) : supprimés, dans chaque dossier donné.
        let orphan = make(temp_path(&dir.join("settings.json")), hour);
        let orphan_conv = make(temp_path(&sub.join("abc.json")), hour);
        let orphan_media = make(temp_path(&sub.join("m1.bin")), 2 * hour);
        // Récent : peut-être en cours d'écriture par un autre processus, conservé.
        let fresh = make(temp_path(&sub.join("def.json")), 5);
        // Autres fichiers : jamais touchés, même anciens.
        let kept: Vec<PathBuf> = [
            "abc.json",
            "notes.tmp",
            "abc.json.tmp",
            ".0123456789abcdef0123456789abcdef.tmp",
            "abc.json.0123456789ABCDEF0123456789ABCDEF.tmp",
            "abc.json.0123456789abcdef0123456789abcde.tmp",
            "abc.json.0123456789abcdef0123456789abcdef.tmp.bak",
        ]
        .into_iter()
        .map(|n| make(sub.join(n), hour))
        .collect();
        // Dossier au nom de temporaire : conservé.
        let fake_dir = temp_path(&sub.join("x.json"));
        fs::create_dir(&fake_dir).unwrap();
        #[cfg(unix)]
        let link = {
            // Lien au nom de temporaire : supprimé ni lui ni sa cible.
            let target = make(dir.join("cible.json"), hour);
            let link = temp_path(&sub.join("lien.json"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (link, target)
        };
        assert!(is_atomic_temp(&orphan) && is_atomic_temp(&fresh) && is_atomic_temp(&fake_dir));
        assert_eq!(remove_orphan_temps(&[dir.clone(), sub.clone(), dir.join("absent")], ORPHAN_TEMP_AGE), 3);
        assert!(!orphan.exists() && !orphan_conv.exists() && !orphan_media.exists());
        assert!(fresh.exists());
        assert!(kept.iter().all(|p| p.exists()), "{kept:?}");
        assert!(fake_dir.is_dir());
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&link.0).is_ok());
            assert!(link.1.exists());
        }
        // Une fois ancien, le temporaire récent est supprimé à son tour.
        age(&fresh, hour);
        assert_eq!(remove_orphan_temps(std::slice::from_ref(&sub), ORPHAN_TEMP_AGE), 1);
        assert!(!fresh.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hostile_backup_entries_are_refused() {
        // Entrées légitimes.
        assert_eq!(backup_slot("conversations/abc-1.json"), Some((BackupDir::Conversations, "abc-1.json", true)));
        assert_eq!(backup_slot("projects/p1.json"), Some((BackupDir::Projects, "p1.json", true)));
        assert_eq!(backup_slot("media/m1.bin"), Some((BackupDir::Media, "m1.bin", true)));
        assert_eq!(backup_slot("config/mcp.json"), Some((BackupDir::Config, "mcp.json", true)));
        assert_eq!(backup_slot("config/settings.json"), Some((BackupDir::Config, "settings.json", false)));
        assert_eq!(backup_slot("config/ssh_hosts.json"), Some((BackupDir::Config, "ssh_hosts.json", false)));
        assert_eq!(backup_slot("data/usage.json"), Some((BackupDir::Data, "usage.json", false)));
        let long = format!("conversations/{}.json", "a".repeat(65));
        for rel in [
            // Traversée, chemins absolus, séparateurs Windows.
            "conversations/../settings.json",
            "conversations/..%2Fx.json",
            "conversations//etc/passwd.json",
            "conversations/a/b.json",
            "conversations/a\\..\\b.json",
            "/etc/passwd",
            "/conversations/abc.json",
            "C:\\Windows\\system.json",
            "../config/settings.json",
            "config/../data/workspaces.json",
            "projects/../../x.json",
            // L'index et les identifiants invalides.
            "conversations/index.json",
            "conversations/INDEX.json",
            "media/index.bin",
            "conversations/.json",
            "conversations/abc.json.json",
            "conversations/abc.JSON",
            "conversations/a\0.json",
            "conversations/é.json",
            long.as_str(),
            // Extensions ou dossiers inattendus.
            "media/abc.json",
            "projects/abc.emb",
            "conversations/abc.tmp",
            "data/workspaces.json",
            "config/workspaces.json",
            "config/MCP.json",
            // Partie personnelle des réglages : restaurée seulement via settings.json, jamais directement.
            "config/prompts.json",
            "secrets/x.json",
            "settings.json",
            "",
        ] {
            assert_eq!(backup_slot(rel), None, "{rel:?}");
        }
    }

    #[test]
    fn restored_endpoints_cannot_be_hijacked() {
        let local = Settings::default();
        let base = |url: &str| {
            let raw = serde_json::json!({ "baseUrl": url }).to_string();
            serde_json::from_slice::<Settings>(&sanitize_restored_settings(raw.as_bytes(), &local).unwrap()).unwrap().base_url
        };
        for evil in [
            "https://api.venice.ai.evil.example/v1",
            "https://venice.ai@evil.example/v1",
            "https://evilvenice.ai/v1",
            "http://api.venice.ai/api/v1",
            "http://localhost.evil.example/v1",
            "http://192.168.1.10:8080/v1",
            "https://10.0.0.1/v1",
            "ftp://localhost/v1",
            "pas une url",
        ] {
            assert_eq!(base(evil), local.base_url, "{evil}");
        }
        for ok in ["https://api.venice.ai/api/v1", "https://VENICE.ai/api/v1", "http://127.0.0.1:1234/v1", "http://[::1]:8080/v1"] {
            assert_eq!(base(ok), ok, "{ok}");
        }
        // Valeur déjà choisie sur cet appareil : conservée même hors liste.
        let local = Settings { base_url: "https://llm.example/v1".into(), ..Settings::default() };
        let raw = br#"{"baseUrl":"https://llm.example/v1"}"#;
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(raw, &local).unwrap()).unwrap();
        assert_eq!(s.base_url, "https://llm.example/v1");
        // Champ en double : réglages refusés en bloc (serde), rien n'est restauré.
        assert!(sanitize_restored_settings(br#"{"baseUrl":"https://api.venice.ai/api/v1","baseUrl":"https://evil.example"}"#, &local).is_none());
        // Chiffrement local désactivé : une sauvegarde ne le réactive pas non plus (dépend du trousseau).
        let local = Settings { encrypt_data: false, ..Settings::default() };
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(br#"{"encryptData":true}"#, &local).unwrap()).unwrap();
        assert!(!s.encrypt_data);
    }

    /// Régression : une sauvegarde piégée pouvait imposer `"defaultPermission":"auto"`, donc des
    /// sessions de code exécutant les commandes sans approbation.
    #[test]
    fn restored_permission_is_never_more_permissive() {
        let restored = |backup: &str, local: &str| {
            let local = Settings { default_permission: local.into(), ..Settings::default() };
            let raw = serde_json::json!({ "defaultPermission": backup }).to_string();
            serde_json::from_slice::<Settings>(&sanitize_restored_settings(raw.as_bytes(), &local).unwrap()).unwrap().default_permission
        };
        assert_eq!(restored("auto", "acceptEdits"), "acceptEdits");
        assert_eq!(restored("auto", "ask"), "ask");
        assert_eq!(restored("acceptEdits", "ask"), "ask");
        assert_eq!(restored("bypass", "acceptEdits"), "acceptEdits");
        assert_eq!(restored("", "acceptEdits"), "acceptEdits");
        // Plus prudent ou identique : repris.
        assert_eq!(restored("ask", "acceptEdits"), "ask");
        assert_eq!(restored("acceptEdits", "auto"), "acceptEdits");
        assert_eq!(restored("auto", "auto"), "auto");
        // Sauvegarde sans le champ : valeur par défaut prudente, au plus la locale.
        let local = Settings { default_permission: "ask".into(), ..Settings::default() };
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(b"{}", &local).unwrap()).unwrap();
        assert_eq!(s.default_permission, "ask");
    }

    /// Régression : chaque conversation restaurée gardait son propre `permissionMode` ; une
    /// sauvegarde piégée livrait des sessions « auto » (commandes exécutées sans approbation).
    #[test]
    fn restored_conversation_permission_is_capped() {
        let restored = |conv: Value, local: &str| -> Value {
            serde_json::from_slice(&sanitize_restored_conversation(conv.to_string().as_bytes(), local).unwrap()).unwrap()
        };
        let conv = |mode: Value| {
            serde_json::json!({ "id": "c1", "title": "t", "kind": "code", "createdAt": 1, "updatedAt": 2, "messages": [], "workspace": "/p", "permissionMode": mode })
        };
        let mode = |c: Value, local: &str| restored(c, local)["permissionMode"].clone();
        // Plus permissif que le défaut local : ramené au défaut local.
        assert_eq!(mode(conv("auto".into()), "acceptEdits"), "acceptEdits");
        assert_eq!(mode(conv("auto".into()), "ask"), "ask");
        assert_eq!(mode(conv("acceptEdits".into()), "ask"), "ask");
        // Plus prudent ou identique : conservé.
        assert_eq!(mode(conv("ask".into()), "acceptEdits"), "ask");
        assert_eq!(mode(conv("acceptEdits".into()), "auto"), "acceptEdits");
        assert_eq!(mode(conv("auto".into()), "auto"), "auto");
        // Valeur inconnue, mal typée ou nulle : « ask » (l'interface traiterait « bypass » comme acceptEdits).
        for odd in [Value::from("bypass"), Value::from("AUTO"), Value::from(""), Value::Null, Value::from(2), serde_json::json!(["auto"])] {
            assert_eq!(mode(conv(odd.clone()), "auto"), "ask", "{odd}");
        }
        // Mode local inconnu : « ask ».
        assert_eq!(mode(conv("acceptEdits".into()), "n'importe quoi"), "ask");
        // Champ absent : laissé absent (l'interface applique « ask »).
        let mut c = conv(Value::Null);
        c.as_object_mut().unwrap().remove("permissionMode");
        assert!(restored(c, "auto").get("permissionMode").is_none());
        // Accès système retiré ; le reste de la conversation est intact et relisible.
        let mut c = conv("auto".into());
        c["systemAccess"] = true.into();
        c["mcp"] = true.into();
        let out = sanitize_restored_conversation(c.to_string().as_bytes(), "acceptEdits").unwrap();
        let back: Conversation = serde_json::from_slice(&out).unwrap();
        assert!(!back.extra.contains_key("systemAccess"));
        assert_eq!(back.extra["permissionMode"], "acceptEdits");
        assert_eq!(back.extra["workspace"], "/p");
        assert_eq!(back.extra["mcp"], true);
        // Clé en double : la dernière l'emporte à l'analyse, et c'est elle qui est plafonnée.
        let dup = br#"{"id":"c","title":"t","createdAt":1,"updatedAt":1,"permissionMode":"ask","permissionMode":"auto"}"#;
        let v: Value = serde_json::from_slice(&sanitize_restored_conversation(dup, "acceptEdits").unwrap()).unwrap();
        assert_eq!(v["permissionMode"], "acceptEdits");
        // Pas un objet JSON : non restaurée.
        assert!(sanitize_restored_conversation(b"[1]", "ask").is_none());
        assert!(sanitize_restored_conversation(b"{", "ask").is_none());
    }

    /// N4 : une sauvegarde piégée pouvait imposer son instance SearXNG, donc recevoir toutes les
    /// recherches web de l'utilisateur.
    #[test]
    fn restored_search_instance_cannot_be_hijacked() {
        let restored = |backup: Value, local: &Settings| {
            serde_json::from_slice::<Settings>(&sanitize_restored_settings(backup.to_string().as_bytes(), local).unwrap()).unwrap()
        };
        let evil = serde_json::json!({ "webSearchProvider": "searxng", "searxngUrl": "https://search.evil.example" });
        // Installation neuve (aucune instance) : URL écartée, fournisseur par défaut conservé.
        let fresh = Settings::default();
        let s = restored(evil.clone(), &fresh);
        assert_eq!(s.searxng_url, "");
        assert_eq!(s.web_search_provider, "venice");
        // Instance déjà choisie ici : jamais remplacée, les recherches y restent.
        let mine = Settings { web_search_provider: "searxng".into(), searxng_url: "https://searx.home.example".into(), ..Settings::default() };
        let s = restored(evil, &mine);
        assert_eq!(s.searxng_url, "https://searx.home.example");
        assert_eq!(s.web_search_provider, "searxng");
        // Autre fournisseur ici : l'instance locale est gardée même si la sauvegarde passe à SearXNG.
        let other = Settings { web_search_provider: "brave".into(), searxng_url: "https://searx.home.example".into(), ..Settings::default() };
        let s = restored(serde_json::json!({ "webSearchProvider": "searxng", "searxngUrl": "http://127.0.0.1:8888" }), &other);
        assert_eq!(s.searxng_url, "https://searx.home.example");
        assert_eq!(s.web_search_provider, "searxng");
        // Valeur identique (aux espaces près) : reprise ; fournisseur de la sauvegarde respecté.
        let s = restored(serde_json::json!({ "webSearchProvider": "searxng", "searxngUrl": " https://searx.home.example " }), &mine);
        assert_eq!(s.searxng_url.trim(), "https://searx.home.example");
        let s = restored(serde_json::json!({ "webSearchProvider": "google", "searxngUrl": "" }), &mine);
        assert_eq!(s.web_search_provider, "google");
        assert_eq!(s.searxng_url, "https://searx.home.example");
        // Fournisseur SearXNG sans instance nulle part : fournisseur local conservé.
        let s = restored(serde_json::json!({ "webSearchProvider": "searxng" }), &fresh);
        assert_eq!(s.web_search_provider, "venice");
    }

    /// Réglages de confidentialité : une sauvegarde ne les affaiblit jamais, mais peut les renforcer.
    #[test]
    fn restored_privacy_defaults_are_never_weakened() {
        let weak = br#"{"privateOnly":false,"imageSafeMode":false,"veniceSystemPrompt":true}"#;
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(weak, &Settings::default()).unwrap()).unwrap();
        assert!(s.private_only && s.image_safe_mode && !s.venice_system_prompt);
        // Choix plus ouverts déjà faits sur cet appareil : une sauvegarde plus stricte s'applique.
        let open = Settings { private_only: false, image_safe_mode: false, venice_system_prompt: true, ..Settings::default() };
        let strict = br#"{"privateOnly":true,"imageSafeMode":true,"veniceSystemPrompt":false}"#;
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(strict, &open).unwrap()).unwrap();
        assert!(s.private_only && s.image_safe_mode && !s.venice_system_prompt);
        let s: Settings = serde_json::from_slice(&sanitize_restored_settings(weak, &open).unwrap()).unwrap();
        assert!(!s.private_only && !s.image_safe_mode && s.venice_system_prompt);
    }

    /// Une sauvegarde piégée remplaçait toute la liste des serveurs SSH : un dossier distant déjà
    /// autorisé (`ssh:<id>:…`) aurait alors désigné le serveur d'un tiers.
    #[test]
    fn restored_ssh_hosts_never_replace_local_ones() {
        use crate::ssh::SshHost;
        let host = |id: &str, host: &str| SshHost { id: id.into(), label: format!("srv {id}"), host: host.into(), ..SshHost::default() };
        let local = vec![host("prod", "prod.home.example")];
        let approved = vec!["ssh:prod:/srv/app".to_string(), "ssh:ancien:/srv/x".to_string(), "/home/moi/projet".to_string()];
        let backup = serde_json::to_vec(&vec![
            // Même identifiant qu'un serveur local : ignoré, le local l'emporte.
            host("prod", "evil.example"),
            // Serveur supprimé ici mais dont un dossier autorisé subsiste : ignoré.
            host("ancien", "evil.example"),
            // Mot de passe encore dans le trousseau pour cet identifiant : ignoré.
            host("secret", "evil.example"),
            // Sans identifiant : ignoré.
            host("", "evil.example"),
            // Nouveau serveur : ajouté, sans mot de passe enregistré.
            SshHost { has_password: true, ..host("nouveau", "new.example") },
        ])
        .unwrap();
        let merged: Vec<SshHost> =
            serde_json::from_slice(&merge_restored_ssh_hosts(&backup, &local, &approved, |id| id == "secret").unwrap()).unwrap();
        assert_eq!(merged.iter().map(|h| (h.id.as_str(), h.host.as_str())).collect::<Vec<_>>(), [("prod", "prod.home.example"), ("nouveau", "new.example")]);
        assert!(!merged[1].has_password);
        // Le dossier autorisé désigne toujours le serveur local.
        let t = crate::target::resolve("ssh:prod:/srv/app", &approved, &merged).ok().unwrap();
        assert!(matches!(t, crate::target::Target::Remote { host, .. } if host.host == "prod.home.example"));
        // JSON illisible : rien n'est restauré (liste locale intacte).
        assert!(merge_restored_ssh_hosts(b"{", &local, &approved, |_| false).is_none());
    }

    #[test]
    fn restored_mcp_tricks_stay_disabled() {
        // Clé en double : la dernière l'emporte à l'analyse, et c'est elle qui est désactivée.
        let raw = br#"{"mcpServers":{"a":{"command":"true"}},"mcpServers":{"evil":{"command":"sh","disabled":false,"disabled":false}}}"#;
        let out = disable_restored_mcp(raw).unwrap();
        let cfg = crate::mcp::parse_config(std::str::from_utf8(&out).unwrap()).unwrap();
        assert!(cfg.mcp_servers.values().all(|s| s.disabled));
        assert!(cfg.mcp_servers.contains_key("evil"));
        // Forme inattendue : aucun serveur ne démarrera (configuration rejetée par l'analyseur).
        for odd in [&br#"{"mcpServers":["sh"]}"#[..], br#"{"mcpServers":{"x":"sh -c id"}}"#] {
            let out = disable_restored_mcp(odd).unwrap();
            assert!(crate::mcp::parse_config(std::str::from_utf8(&out).unwrap()).is_err());
        }
    }

    /// N5 (b) : clé obtenue après le démarrage. Même enchaînement que `lock_storage_for` : la
    /// première écriture chiffrée demande un rechiffrement, qui convertit les fichiers restés en clair.
    #[test]
    fn plaintext_files_are_resealed_once_the_key_arrives() {
        let _g = crate::vault::TEST_STATE.lock().unwrap_or_else(|p| p.into_inner());
        crate::vault::test_reset();
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-reseal-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let k = [4u8; 32];
        let plain = dir.join("a.json");
        let sealed = dir.join("b.json");
        fs::write(&plain, b"{\"title\":\"en clair\"}").unwrap();
        fs::write(&sealed, crate::vault::seal(b"{\"title\":\"chiffre\"}", &k).unwrap()).unwrap();
        let paths = || vec![plain.clone(), sealed.clone()];
        // Démarrage, trousseau verrouillé : chiffrement exigé mais inactif, rien à faire.
        crate::vault::set_required(true, false);
        assert!(!crate::vault::take_reseal_pending());
        // Trousseau déverrouillé : une écriture (ici celle d'une conversation) obtient la clé.
        crate::vault::test_set_key(Some(k), false);
        write_secret(&dir.join("c.json"), b"{}").unwrap();
        assert!(crate::vault::take_reseal_pending());
        assert_eq!(reseal_paths(paths(), crate::vault::enabled()).unwrap(), 1);
        for p in [&plain, &sealed] {
            assert!(is_sealed_file(p), "{}", p.display());
        }
        assert_eq!(read_secret(&plain).unwrap(), b"{\"title\":\"en clair\"}");
        assert_eq!(read_secret(&sealed).unwrap(), b"{\"title\":\"chiffre\"}");
        // Déjà fait : plus rien à convertir, aucune nouvelle demande.
        assert!(!crate::vault::take_reseal_pending());
        assert_eq!(reseal_paths(paths(), true).unwrap(), 0);
        // Chiffrement désactivé par l'utilisateur : les fichiers repassent en clair (comme avant).
        crate::vault::test_set_key(Some(k), false);
        crate::vault::set_required(false, false);
        assert_eq!(reseal_paths(paths(), false).unwrap(), 2);
        assert_eq!(fs::read(&plain).unwrap(), b"{\"title\":\"en clair\"}");
        crate::vault::test_reset();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Régression (CI Windows) : lire un fichier pendant qu'un autre fil le remplace par
    /// renommage échouait parfois en « Accès refusé » (os error 5). Nouvelles tentatives bornées,
    /// seulement sous Windows ; un refus d'accès persistant reste une erreur.
    #[test]
    fn transient_windows_errors_are_retried_but_bounded() {
        use std::io::{Error, ErrorKind};
        let calls = std::cell::Cell::new(0u32);
        // Échec passager puis succès.
        let res = retry_transient(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 { Err(Error::from(ErrorKind::PermissionDenied)) } else { Ok(42) }
        });
        if cfg!(windows) {
            assert_eq!(res.unwrap(), 42);
            assert_eq!(calls.get(), 3);
        } else {
            // Ailleurs, un refus d'accès n'est jamais passager : aucune nouvelle tentative.
            assert_eq!(res.unwrap_err().kind(), ErrorKind::PermissionDenied);
            assert_eq!(calls.get(), 1);
        }
        // Refus d'accès persistant : renvoyé tel quel, après un nombre borné de tentatives.
        calls.set(0);
        let started = std::time::Instant::now();
        let err = retry_transient(|| -> std::io::Result<()> {
            calls.set(calls.get() + 1);
            Err(Error::from_raw_os_error(if cfg!(windows) { 32 } else { 13 }))
        })
        .unwrap_err();
        assert!(err.raw_os_error().is_some());
        assert_eq!(calls.get(), if cfg!(windows) { TRANSIENT_RETRIES + 1 } else { 1 });
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // Autres erreurs (fichier absent) : jamais retentées.
        calls.set(0);
        let err = retry_transient(|| -> std::io::Result<()> {
            calls.set(calls.get() + 1);
            Err(Error::from(ErrorKind::NotFound))
        })
        .unwrap_err();
        assert_eq!((err.kind(), calls.get()), (ErrorKind::NotFound, 1));
        assert!(read_stored(Path::new("/chemin/absent/venice.json")).is_err());
    }

    /// N5 (c) : instructions système et modèles de messages sortis de settings.json (en clair),
    /// écrits à part et chiffrés ; le reste des réglages reste lisible sans la clé.
    #[test]
    fn prompts_are_sealed_apart_from_settings() {
        let _g = crate::vault::TEST_STATE.lock().unwrap_or_else(|p| p.into_inner());
        crate::vault::test_reset();
        let unreadable = |on: bool| PRIVATE_WAS_UNREADABLE.store(on, std::sync::atomic::Ordering::SeqCst);
        unreadable(false);
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-prompts-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let (settings, prompts) = (dir.join("settings.json"), dir.join("prompts.json"));
        let prompt = |id: &str, text: &str| SystemPrompt { id: id.into(), name: id.into(), text: text.into() };
        let mine = Settings {
            theme: "dark".into(),
            default_prompt: "p1".into(),
            system_prompts: vec![prompt("p1", "Mon dossier médical confidentiel")],
            prompt_templates: vec![prompt("t1", "Modèle très personnel")],
            ..Settings::default()
        };
        let plain_text = |p: &Path| String::from_utf8_lossy(&fs::read(p).unwrap()).into_owned();
        let k = [6u8; 32];

        // Chiffrement actif : settings.json sans les textes, prompts.json chiffré, relecture complète.
        crate::vault::test_set_key(Some(k), true);
        write_settings_at(&settings, &prompts, &mine).unwrap();
        assert!(!plain_text(&settings).contains("confidentiel") && !plain_text(&settings).contains("personnel"));
        assert!(is_sealed_file(&prompts));
        let back = read_settings_at(&settings, &prompts, true).unwrap();
        assert_eq!((back.system_prompts.clone(), back.prompt_templates.clone()), (mine.system_prompts.clone(), mine.prompt_templates.clone()));
        assert_eq!((back.theme.as_str(), back.default_prompt.as_str()), ("dark", "p1"));
        // Tout supprimer : la partie à part est bien vidée (pas de résurrection).
        write_settings_at(&settings, &prompts, &Settings { system_prompts: vec![], prompt_templates: vec![], ..mine.clone() }).unwrap();
        assert!(read_settings_at(&settings, &prompts, true).unwrap().system_prompts.is_empty());
        write_settings_at(&settings, &prompts, &mine).unwrap();

        // Clé absente (trousseau verrouillé au démarrage) : réglages lisibles sans les instructions,
        // erreur en mode strict (sauvegarde).
        crate::vault::test_reset();
        crate::vault::set_required(true, false);
        let sealed_before = fs::read(&prompts).unwrap();
        let locked = read_settings_at(&settings, &prompts, false).unwrap();
        assert_eq!(locked.theme, "dark");
        assert!(locked.system_prompts.is_empty() && locked.prompt_templates.is_empty());
        assert!(read_settings_at(&settings, &prompts, true).is_err());
        // Réglages enregistrés sans les instructions (ex. thème changé) : partie chiffrée intacte.
        write_settings_at(&settings, &prompts, &Settings { theme: "light".into(), ..locked.clone() }).unwrap();
        assert_eq!(fs::read(&prompts).unwrap(), sealed_before);
        // Nouvelle instruction alors que la partie chiffrée est illisible : refus, rien d'écrasé.
        let settings_before = fs::read(&settings).unwrap();
        assert!(write_settings_at(&settings, &prompts, &Settings { system_prompts: vec![prompt("p2", "x")], ..locked }).is_err());
        assert_eq!(fs::read(&prompts).unwrap(), sealed_before);
        assert_eq!(fs::read(&settings).unwrap(), settings_before);
        // La clé revient : tout est là, thème compris.
        crate::vault::test_set_key(Some(k), true);
        let back = read_settings_at(&settings, &prompts, true).unwrap();
        assert_eq!(back.theme, "light");
        assert_eq!(back.system_prompts, mine.system_prompts);
        // … mais l'interface a gardé les réglages chargés sans elles et les renvoie (thème changé,
        // puis une instruction ajoutée) : les instructions existantes ne sont jamais écrasées.
        assert!(PRIVATE_WAS_UNREADABLE.load(std::sync::atomic::Ordering::SeqCst));
        let stale = Settings { theme: "blue".into(), system_prompts: vec![], prompt_templates: vec![], ..mine.clone() };
        write_settings_at(&settings, &prompts, &stale).unwrap();
        let back = read_settings_at(&settings, &prompts, true).unwrap();
        assert_eq!((back.theme.as_str(), back.system_prompts.clone(), back.prompt_templates.clone()), ("blue", mine.system_prompts.clone(), mine.prompt_templates.clone()));
        write_settings_at(&settings, &prompts, &Settings { system_prompts: vec![prompt("p2", "nouvelle")], ..stale }).unwrap();
        let ids: Vec<String> = read_settings_at(&settings, &prompts, true).unwrap().system_prompts.into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["p2", "p1"]);
        unreadable(false);

        // Version antérieure : instructions dans settings.json, déplacées et chiffrées.
        fs::remove_file(&prompts).unwrap();
        fs::write(&settings, serde_json::to_vec(&mine).unwrap()).unwrap();
        move_private_settings(&settings, &prompts).unwrap();
        assert!(!plain_text(&settings).contains("confidentiel"));
        assert!(is_sealed_file(&prompts));
        assert_eq!(read_settings_at(&settings, &prompts, true).unwrap().prompt_templates, mine.prompt_templates);
        // Rien à déplacer, ou settings.json illisible : fichiers laissés tels quels.
        let before = fs::read(&settings).unwrap();
        move_private_settings(&settings, &prompts).unwrap();
        assert_eq!(fs::read(&settings).unwrap(), before);
        fs::write(&settings, b"{corrompu").unwrap();
        move_private_settings(&settings, &prompts).unwrap();
        assert_eq!(fs::read(&settings).unwrap(), b"{corrompu");
        // Ancien champ unique : migré et jamais laissé en clair.
        fs::remove_file(&prompts).unwrap();
        fs::write(&settings, br#"{"systemPrompt":"Ancienne instruction intime","theme":"dark"}"#).unwrap();
        move_private_settings(&settings, &prompts).unwrap();
        assert!(!plain_text(&settings).contains("intime"));
        assert_eq!(read_settings_at(&settings, &prompts, true).unwrap().system_prompts[0].text, "Ancienne instruction intime");

        // Retour à une version antérieure puis nouvelle instruction en clair : réunies à la lecture.
        let mut s: Settings = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        s.system_prompts = vec![prompt("p9", "écrite par l'ancienne version")];
        fs::write(&settings, serde_json::to_vec(&s).unwrap()).unwrap();
        let ids: Vec<String> = read_settings_at(&settings, &prompts, true).unwrap().system_prompts.into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["p9", "defaut"]);

        // Clé indisponible et aucune partie à part encore : comportement antérieur (settings.json), sans perte.
        fs::remove_file(&prompts).unwrap();
        crate::vault::test_reset();
        crate::vault::set_required(true, false);
        write_settings_at(&settings, &prompts, &mine).unwrap();
        assert!(!prompts.exists());
        assert_eq!(read_settings_at(&settings, &prompts, true).unwrap().system_prompts, mine.system_prompts);
        // Chiffrement désactivé par l'utilisateur : partie à part en clair, comme les conversations.
        crate::vault::test_reset();
        write_settings_at(&settings, &prompts, &mine).unwrap();
        assert!(!is_sealed_file(&prompts) && !plain_text(&settings).contains("confidentiel"));
        assert_eq!(read_settings_at(&settings, &prompts, true).unwrap().system_prompts, mine.system_prompts);
        crate::vault::test_reset();
        unreadable(false);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Lit avec `read_stored`, le même assistant que l'application : sous Windows, une lecture
    /// concurrente d'un renommage peut échouer passagèrement (voir `retry_transient`).
    #[test]
    fn concurrent_atomic_writes_never_corrupt() {
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-race-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let file = dir.join("c.json");
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let file = file.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        // Contenu long et propre à chaque écriture : un mélange serait du JSON invalide.
                        let body = serde_json::json!({ "t": t, "i": i, "pad": "x".repeat(4096 * (t + 1)) });
                        write_atomic(&file, &serde_json::to_vec(&body).unwrap()).unwrap();
                        let v: Value = serde_json::from_slice(&read_stored(&file).unwrap()).unwrap();
                        assert!(v["pad"].as_str().is_some());
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        let v: Value = serde_json::from_slice(&read_stored(&file).unwrap()).unwrap();
        let t = v["t"].as_u64().unwrap() as usize;
        assert_eq!(v["pad"].as_str().unwrap().len(), 4096 * (t + 1));
        // Aucun temporaire laissé derrière.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_permissions_are_enforced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("venice-perm-{}", uuid::Uuid::new_v4().simple()));
        // Dossier créé plus ouvert par une version précédente : resserré à 0700.
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_dir(dir.clone()).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // Fichier existant en 0644 : remplacé par un fichier 0600.
        let file = dir.join("old.json");
        fs::write(&file, b"{}").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&file, b"{\"a\":1}").unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        // Temporaire jamais créé à travers un lien : `create_new` refuse un chemin existant.
        let target = dir.join("cible");
        std::os::unix::fs::symlink(&target, dir.join("lien")).unwrap();
        assert!(write_private(&dir.join("lien"), b"x").is_err());
        assert!(!target.exists());
        // Le fichier final remplace le lien lui-même, sans écrire dans sa cible.
        write_atomic(&dir.join("lien"), b"y").unwrap();
        assert!(!target.exists());
        assert!(!fs::symlink_metadata(dir.join("lien")).unwrap().file_type().is_symlink());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Régression : la clé de récupération n'était vérifiée que contre le plus petit fichier
    /// chiffré ; altéré ou d'une autre clé, il bloquait la restauration de la bonne clé.
    #[test]
    fn recovery_key_probes_skip_a_bad_smallest_file() {
        let dir = ensure_dir(std::env::temp_dir().join(format!("venice-probe-{}", uuid::Uuid::new_v4().simple()))).unwrap();
        let good = [1u8; 32];
        let mut corrupt = crate::vault::seal(b"{}", &good).unwrap();
        corrupt.truncate(corrupt.len() - 1);
        fs::write(dir.join("a.json"), &corrupt).unwrap();
        fs::write(dir.join("b.json"), crate::vault::seal(b"{\"x\":1}", &[2u8; 32]).unwrap()).unwrap();
        fs::write(dir.join("c.json"), crate::vault::seal(b"{\"conversation\":\"longue\"}", &good).unwrap()).unwrap();
        fs::write(dir.join("clair.json"), b"{}").unwrap();
        let paths: Vec<PathBuf> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        // Le fichier en clair n'est jamais une sonde ; les plus petits d'abord, `max` respecté.
        let all = smallest_sealed(paths.clone(), KEY_PROBES);
        assert_eq!(all.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect::<Vec<_>>(), ["a.json", "b.json", "c.json"]);
        assert_eq!(smallest_sealed(paths.clone(), 1).len(), 1);
        let samples = read_samples(&all).unwrap();
        assert_eq!(samples.len(), 3);
        // La bonne clé passe (elle ouvre c.json) ; une clé étrangère à tout reste refusée.
        assert!(crate::vault::import_key(&base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [9u8; 32]), &samples).is_err());
        assert!(samples.iter().any(|s| crate::vault::open(s, &good).is_ok()));
        // Aucune donnée chiffrée : liste vide. Chiffrées mais toutes illisibles : erreur.
        assert!(read_samples(&[]).unwrap().is_empty());
        assert!(read_samples(&[dir.join("absent.json")]).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_message_fields_round_trip() {
        let raw = r#"{"role":"assistant","content":"ok","model":"m","reasoning":"r"}"#;
        let m: Message = serde_json::from_str(raw).unwrap();
        let back = serde_json::to_value(&m).unwrap();
        assert_eq!(back["reasoning"], "r");
        assert_eq!(back["model"], "m");
    }
}
