//! Chiffrement de bout en bout (E2EE) avec les modèles Venice exécutés en enclave (TEE Intel TDX).
//!
//! 1. Attestation : l'enclave renvoie un « quote » TDX dont le REPORTDATA lie notre nonce
//!    (octets 32-63) et l'adresse Ethereum de sa clé publique (octets 0-19). On vérifie ces
//!    liaisons localement, l'absence de mode debug et les résultats de vérification de Venice,
//!    qui doivent être présents et positifs (refus par défaut).
//!    (La chaîne de certificats Intel n'est pas revérifiée localement : niveau « liaison ».
//!    Voir le TODO de `verify_attestation` : la confiance repose encore sur le service de
//!    vérification de Venice.)
//! 2. Chaque message est chiffré pour la clé de l'enclave : ECDH secp256k1 (clé éphémère du
//!    client), HKDF-SHA256 (info « ecdsa_encryption »), AES-256-GCM ;
//!    format hex(clé publique client 65 o ‖ IV 12 o ‖ chiffré+tag).
//! 3. Les réponses arrivent chiffrées de la même façon vers notre clé publique, morceau par morceau.

use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use k256::elliptic_curve::sec1::ToEncodedPoint;
use k256::{PublicKey, SecretKey};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sha3::Keccak256;

const HKDF_INFO: &[u8] = b"ecdsa_encryption";
/// Taille minimale d'un morceau chiffré : 65 + 12 + 16 octets, en hexadécimal.
const MIN_CIPHER_HEX: usize = 2 * (65 + 12 + 16);
const SESSION_TTL: Duration = Duration::from_secs(30 * 60);

type R<T> = Result<T, String>;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Valeur d'un chiffre hexadécimal (ASCII uniquement).
fn nibble(b: u8) -> R<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err("caractère hexadécimal invalide".into()),
    }
}

/// Décode une chaîne hexadécimale venue du serveur. Travaille sur les octets (jamais de
/// découpage de `str` par index) : un caractère non ASCII renvoie une erreur au lieu de paniquer.
fn unhex(s: &str) -> R<Vec<u8>> {
    let s = s.trim().trim_start_matches("0x");
    if !s.is_ascii() {
        return Err("caractère hexadécimal invalide".into());
    }
    if !s.len().is_multiple_of(2) {
        return Err("hexadécimal de longueur impaire".into());
    }
    let (pairs, _) = s.as_bytes().as_chunks::<2>();
    pairs.iter().map(|&[hi, lo]| -> R<u8> { Ok((nibble(hi)? << 4) | nibble(lo)?) }).collect()
}

fn public_key(hex_key: &str) -> R<PublicKey> {
    let mut bytes = unhex(hex_key)?;
    if bytes.len() == 64 {
        bytes.insert(0, 0x04);
    }
    PublicKey::from_sec1_bytes(&bytes).map_err(|_| "clé publique secp256k1 invalide".to_string())
}

/// Clé AES dérivée de l'ECDH entre notre clé secrète et une clé publique.
fn derive_key(secret: &SecretKey, peer: &PublicKey) -> R<Aes256Gcm> {
    let shared = k256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer.as_affine());
    let mut okm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&[]), shared.raw_secret_bytes())
        .expand(HKDF_INFO, &mut okm)
        .map_err(|_| "dérivation de clé impossible".to_string())?;
    Aes256Gcm::new_from_slice(&okm).map_err(|e| e.to_string())
}

fn uncompressed(pk: &PublicKey) -> Vec<u8> {
    pk.to_encoded_point(false).as_bytes().to_vec()
}

/// Adresse Ethereum d'une clé publique : 20 derniers octets du Keccak-256 des 64 octets X‖Y.
fn eth_address(pk: &PublicKey) -> [u8; 20] {
    let hash = Keccak256::digest(&uncompressed(pk)[1..]);
    hash[12..].try_into().expect("20 octets")
}

/// Chiffre `plain` pour `peer` avec la clé éphémère `secret`.
pub fn encrypt_for(secret: &SecretKey, peer: &PublicKey, plain: &str) -> R<String> {
    let cipher = derive_key(secret, peer)?;
    let iv: [u8; 12] = rand_bytes();
    let ct = cipher.encrypt(Nonce::from_slice(&iv), plain.as_bytes()).map_err(|_| "chiffrement impossible".to_string())?;
    let mut out = uncompressed(&secret.public_key());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&ct);
    Ok(hex(&out))
}

/// Déchiffre un morceau reçu : clé publique éphémère de l'émetteur ‖ IV ‖ chiffré.
pub fn decrypt_with(secret: &SecretKey, chunk: &str) -> R<String> {
    let raw = unhex(chunk)?;
    if raw.len() < 65 + 12 + 16 || raw[0] != 0x04 {
        return Err("morceau chiffré invalide".into());
    }
    let peer = PublicKey::from_sec1_bytes(&raw[..65]).map_err(|_| "clé éphémère invalide".to_string())?;
    let plain = derive_key(secret, &peer)?
        .decrypt(Nonce::from_slice(&raw[65..77]), &raw[77..])
        .map_err(|_| "déchiffrement impossible (session expirée ?)".to_string())?;
    String::from_utf8(plain).map_err(|_| "texte déchiffré invalide".to_string())
}

fn rand_bytes<const N: usize>() -> [u8; N] {
    use aes_gcm::aead::rand_core::RngCore;
    let mut b = [0u8; N];
    OsRng.fill_bytes(&mut b);
    b
}

/// Morceau de réponse : chiffré (hex long), ou espacement laissé en clair par Venice.
pub fn looks_encrypted(s: &str) -> bool {
    s.len() >= MIN_CIPHER_HEX && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// ------------------------------------------------------------------ attestation

/// Résultat de la vérification locale de l'attestation.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Attestation {
    pub model: String,
    pub nonce_bound: bool,
    pub key_bound: bool,
    pub debug: bool,
    /// Vérification complète (chaîne Intel, GPU NVIDIA) annoncée par Venice.
    pub server_verified: Option<bool>,
    pub tee_provider: Option<String>,
}

const TDX_BODY: usize = 48;
const TD_ATTRIBUTES: usize = TDX_BODY + 120;
const REPORT_DATA: usize = TDX_BODY + 520;

fn decode_quote(q: &str) -> R<Vec<u8>> {
    use base64::Engine;
    let q = q.trim().trim_start_matches("0x");
    if q.len().is_multiple_of(2) && q.bytes().all(|b| b.is_ascii_hexdigit()) {
        return unhex(q);
    }
    // Base64 standard ou « URL-safe », avec ou sans remplissage.
    let normalized: String = q
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(normalized)
        .map_err(|_| "quote TDX ni hexadécimal ni base64".to_string())
}

/// Contrôles TDX détaillés du service de vérification de Venice (objet `server_verification`).
const TDX_SERVER_CHECKS: [(&str, &str); 4] = [
    ("/server_verification/tdx/valid", "vérification TDX"),
    ("/server_verification/tdx/signatureValid", "signature du quote TDX"),
    ("/server_verification/tdx/certificateChainValid", "chaîne de certificats TDX"),
    ("/server_verification/tdx/attestationKeyMatch", "clé d'attestation TDX"),
];

/// Exige qu'un résultat de vérification soit présent et vaille exactement `true` :
/// un champ absent, nul ou d'un autre type est un refus (et non un succès implicite).
fn require_true(v: &Value, path: &str, what: &str, errors: &mut Vec<String>) {
    match v.pointer(path) {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => errors.push(format!("Venice signale un échec : {what}")),
        _ => errors.push(format!("Venice ne confirme pas : {what} (champ « {} » absent ou invalide)", path[1..].replace('/', "."))),
    }
}

/// Résultats de vérification renvoyés par Venice, en refus par défaut.
///
/// - `verified` (champ documenté par Venice) doit être présent et à `true`.
/// - Si l'objet `server_verification` est fourni, chacun des contrôles TDX connus doit y être
///   présent et à `true` ; l'attestation GPU NVIDIA, facultative (enclaves sans GPU), doit avoir
///   `valid: true` dès que l'objet `nvidia` est annoncé.
fn server_checks(v: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    require_true(v, "/verified", "vérification de l'enclave", &mut errors);
    if !v["server_verification"].is_null() {
        for (path, what) in TDX_SERVER_CHECKS {
            require_true(v, path, what, &mut errors);
        }
        if !matches!(v.pointer("/server_verification/nvidia"), None | Some(Value::Null)) {
            require_true(v, "/server_verification/nvidia/valid", "attestation GPU NVIDIA", &mut errors);
        }
    }
    errors
}

/// Vérifie l'attestation et renvoie la clé publique de l'enclave.
///
/// TODO(sécurité) : la vérification DCAP locale du quote TDX n'est pas faite — signature ECDSA
/// du quote, chaîne de certificats PCK jusqu'à la racine Intel, statut TCB / révocations — ni
/// l'épinglage des mesures (MRTD, RTMR0-3) sur des valeurs de référence publiées. Seules les
/// liaisons (nonce, clé, modèle) et le bit debug sont contrôlés localement : la confiance dans
/// l'authenticité de l'enclave repose donc encore sur le service de vérification de Venice
/// (`verified`, `server_verification`), exigé ici présent et positif.
pub fn verify_attestation(v: &Value, nonce: &[u8; 32], model: &str) -> R<(PublicKey, Attestation)> {
    let mut errors = Vec::new();
    match v["nonce"].as_str() {
        Some(n) if n.trim_start_matches("0x").to_lowercase() == hex(nonce) => {}
        Some(_) => errors.push("nonce de la réponse différent du nonce envoyé".to_string()),
        None => errors.push("nonce absent de la réponse".to_string()),
    }
    match v["model"].as_str() {
        Some(m) if m == model => {}
        Some(m) => errors.push(format!("attestation d'un autre modèle ({m})")),
        None => errors.push("modèle absent de la réponse".to_string()),
    }
    errors.extend(server_checks(v));
    let key_hex = v["signing_key"].as_str().or(v["signing_public_key"].as_str()).ok_or("aucune clé de l'enclave dans l'attestation")?;
    let model_key = public_key(key_hex)?;
    // Adresse annoncée à part (facultative) : elle doit correspondre à la clé fournie.
    if let Some(addr) = v["signing_address"].as_str() {
        if addr.trim().trim_start_matches("0x").to_lowercase() != hex(&eth_address(&model_key)) {
            errors.push("adresse de signature différente de la clé de l'enclave".to_string());
        }
    }
    let quote = decode_quote(v["intel_quote"].as_str().ok_or("aucun quote TDX dans l'attestation")?)?;
    if quote.len() < REPORT_DATA + 64 {
        return Err("quote TDX trop court".into());
    }
    if u32::from_le_bytes(quote[4..8].try_into().unwrap()) != 0x81 {
        return Err("le quote n'est pas un quote Intel TDX".into());
    }
    let debug = quote[TD_ATTRIBUTES] & 1 != 0;
    if debug {
        errors.push("l'enclave tourne en mode DEBUG : elle n'est pas digne de confiance".into());
    }
    let report = &quote[REPORT_DATA..REPORT_DATA + 64];
    let nonce_bound = report[32..64] == nonce[..] || report[32..64] == Sha256::digest(nonce)[..];
    if !nonce_bound {
        errors.push("notre nonce n'apparaît pas dans le REPORTDATA (attestation rejouée ?)".into());
    }
    let key_bound = report[..20] == eth_address(&model_key);
    if !key_bound {
        errors.push("la clé de l'enclave n'est pas liée au quote TDX".into());
    }
    if !errors.is_empty() {
        return Err(format!("Attestation de l'enclave refusée : {}", errors.join(" ; ")));
    }
    Ok((
        model_key,
        Attestation {
            model: model.to_owned(),
            nonce_bound,
            key_bound,
            debug,
            server_verified: v["verified"].as_bool(),
            tee_provider: v["tee_provider"].as_str().map(str::to_owned),
        },
    ))
}

// ------------------------------------------------------------------ session

/// Clé éphémère du client et clé vérifiée de l'enclave, pour un modèle.
pub struct Session {
    pub secret: SecretKey,
    pub model_key: PublicKey,
    pub attestation: Attestation,
    created: Instant,
}

impl Session {
    pub fn new(model_key: PublicKey, attestation: Attestation) -> Self {
        Self { secret: SecretKey::random(&mut OsRng), model_key, attestation, created: Instant::now() }
    }

    pub fn fresh(&self, model: &str) -> bool {
        self.attestation.model == model && self.created.elapsed() < SESSION_TTL
    }

    pub fn client_pub_hex(&self) -> String {
        hex(&uncompressed(&self.secret.public_key()))
    }

    pub fn model_pub_hex(&self) -> String {
        hex(&uncompressed(&self.model_key))
    }

    pub fn encrypt(&self, plain: &str) -> R<String> {
        encrypt_for(&self.secret, &self.model_key, plain)
    }

    /// Morceau de réponse : déchiffré, ou espacement en clair accepté tel quel.
    pub fn decrypt(&self, chunk: &str) -> R<String> {
        if chunk.trim().is_empty() {
            return Ok(chunk.to_owned());
        }
        if !looks_encrypted(chunk) {
            return Err("réponse non chiffrée reçue d'un modèle E2EE : abandon".into());
        }
        decrypt_with(&self.secret, chunk)
    }
}

/// Nonce aléatoire de 32 octets pour l'attestation.
pub fn nonce() -> [u8; 32] {
    rand_bytes()
}

pub fn nonce_hex(n: &[u8; 32]) -> String {
    hex(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_and_response_round_trip() {
        // L'enclave (côté serveur) et le client ont chacun leur paire de clés.
        let enclave = SecretKey::random(&mut OsRng);
        let client = SecretKey::random(&mut OsRng);
        // Requête : chiffrée pour l'enclave, préfixée de la clé publique du client.
        let req = encrypt_for(&client, &enclave.public_key(), "Bonjour l'enclave").unwrap();
        assert!(looks_encrypted(&req));
        assert_eq!(&req[..130], hex(&uncompressed(&client.public_key())));
        assert_eq!(decrypt_with(&enclave, &req).unwrap(), "Bonjour l'enclave");
        // Réponse : chiffrée pour le client avec une clé éphémère de l'enclave.
        let eph = SecretKey::random(&mut OsRng);
        let resp = encrypt_for(&eph, &client.public_key(), "Réponse ✓").unwrap();
        assert_eq!(decrypt_with(&client, &resp).unwrap(), "Réponse ✓");
        // Un tiers ne peut pas déchiffrer.
        let other = SecretKey::random(&mut OsRng);
        assert!(decrypt_with(&other, &resp).is_err());
    }

    /// Quote TDX minimal : en-tête (type 0x81), attributs, REPORTDATA.
    fn fake_quote(report: &[u8; 64], debug: bool) -> String {
        let mut q = vec![0u8; REPORT_DATA + 64 + 16];
        q[4..8].copy_from_slice(&0x81u32.to_le_bytes());
        q[TD_ATTRIBUTES] = debug as u8;
        q[REPORT_DATA..REPORT_DATA + 64].copy_from_slice(report);
        hex(&q)
    }

    #[test]
    fn attestation_binding_is_checked() {
        let enclave = SecretKey::random(&mut OsRng);
        let n = nonce();
        let mut report = [0u8; 64];
        report[..20].copy_from_slice(&eth_address(&enclave.public_key()));
        report[32..].copy_from_slice(&Sha256::digest(n));
        let key = hex(&uncompressed(&enclave.public_key()));
        let ok = json!({ "nonce": hex(&n), "model": "e2ee-m", "signing_key": key, "intel_quote": fake_quote(&report, false), "verified": true });
        let (pk, a) = verify_attestation(&ok, &n, "e2ee-m").unwrap();
        assert_eq!(pk, enclave.public_key());
        assert!(a.nonce_bound && a.key_bound && !a.debug);
        // Mode debug, autre nonce, autre clé, autre modèle : refusés.
        let debug = json!({ "signing_key": key, "intel_quote": fake_quote(&report, true) });
        assert!(verify_attestation(&debug, &n, "e2ee-m").unwrap_err().contains("DEBUG"));
        assert!(verify_attestation(&ok, &nonce(), "e2ee-m").is_err());
        let other = hex(&uncompressed(&SecretKey::random(&mut OsRng).public_key()));
        let wrong_key = json!({ "signing_key": other, "intel_quote": fake_quote(&report, false) });
        assert!(verify_attestation(&wrong_key, &n, "e2ee-m").unwrap_err().contains("liée"));
        assert!(verify_attestation(&ok, &n, "autre").is_err());
        let failed = json!({ "signing_key": key, "intel_quote": fake_quote(&report, false), "server_verification": { "tdx": { "valid": false } } });
        assert!(verify_attestation(&failed, &n, "e2ee-m").is_err());
    }

    #[test]
    fn attestation_fails_closed() {
        let enclave = SecretKey::random(&mut OsRng);
        let n = nonce();
        let mut report = [0u8; 64];
        report[..20].copy_from_slice(&eth_address(&enclave.public_key()));
        report[32..].copy_from_slice(&Sha256::digest(n));
        let base = json!({
            "nonce": hex(&n),
            "model": "e2ee-m",
            "signing_key": hex(&uncompressed(&enclave.public_key())),
            "intel_quote": fake_quote(&report, false),
            "verified": true,
        });
        let with = |patch: Value| {
            let mut v = base.clone();
            for (k, x) in patch.as_object().unwrap() {
                if x.is_null() {
                    v.as_object_mut().unwrap().remove(k);
                } else {
                    v[k] = x.clone();
                }
            }
            verify_attestation(&v, &n, "e2ee-m")
        };
        assert!(with(json!({})).is_ok());
        // `verified`, nonce et modèle absents ou non booléens : refus, pas succès implicite.
        assert!(with(json!({ "verified": null })).unwrap_err().contains("absent"));
        assert!(with(json!({ "verified": "true" })).is_err());
        assert!(with(json!({ "verified": false })).unwrap_err().contains("échec"));
        assert!(with(json!({ "nonce": null })).is_err());
        assert!(with(json!({ "model": null })).is_err());
        // `server_verification` fourni : tous les contrôles TDX doivent y être à `true`.
        let tdx = json!({ "valid": true, "signatureValid": true, "certificateChainValid": true, "attestationKeyMatch": true });
        assert!(with(json!({ "server_verification": { "tdx": tdx } })).is_ok());
        assert!(with(json!({ "server_verification": { "tdx": tdx, "nvidia": null } })).is_ok());
        assert!(with(json!({ "server_verification": { "tdx": tdx, "nvidia": { "valid": true } } })).is_ok());
        assert!(with(json!({ "server_verification": { "tdx": tdx, "nvidia": { "valid": false } } })).is_err());
        assert!(with(json!({ "server_verification": { "tdx": tdx, "nvidia": {} } })).is_err());
        let partial = json!({ "valid": true, "signatureValid": true });
        let err = with(json!({ "server_verification": { "tdx": partial } })).unwrap_err();
        assert!(err.contains("server_verification.tdx.certificateChainValid"));
        assert!(err.contains("server_verification.tdx.attestationKeyMatch"));
        assert!(with(json!({ "server_verification": {} })).is_err());
        // Adresse de signature annoncée : doit être celle de la clé.
        let addr = format!("0x{}", hex(&eth_address(&enclave.public_key())));
        assert!(with(json!({ "signing_address": addr })).is_ok());
        assert!(with(json!({ "signing_address": format!("0x{}", "00".repeat(20)) })).is_err());
    }

    #[test]
    fn unhex_rejects_hostile_input() {
        assert_eq!(unhex("0x00ff10").unwrap(), vec![0x00, 0xff, 0x10]);
        assert_eq!(unhex("ABcd").unwrap(), vec![0xab, 0xcd]);
        assert!(unhex("abc").is_err());
        assert!(unhex("+f").is_err());
        // Caractères multi-octets : erreur, et non panique sur une frontière de caractère.
        assert!(unhex("é").is_err());
        assert!(unhex("aé").is_err());
        assert!(unhex("€0").is_err());
        assert!(decrypt_with(&SecretKey::random(&mut OsRng), &"é".repeat(100)).is_err());
        assert!(public_key("ü").is_err());
    }

    #[test]
    fn plaintext_chunks() {
        let s = Session::new(SecretKey::random(&mut OsRng).public_key(), Attestation {
            model: "m".into(),
            nonce_bound: true,
            key_bound: true,
            debug: false,
            server_verified: None,
            tee_provider: None,
        });
        assert_eq!(s.decrypt("\n\n").unwrap(), "\n\n");
        assert!(s.decrypt("texte en clair").is_err());
        assert!(s.fresh("m") && !s.fresh("autre"));
    }
}

