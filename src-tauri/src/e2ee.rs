//! Chiffrement de bout en bout (E2EE) avec les modèles Venice exécutés en enclave (TEE Intel TDX).
//!
//! 1. Attestation : l'enclave renvoie un « quote » TDX dont le REPORTDATA lie notre nonce
//!    (octets 32-63) et l'adresse Ethereum de sa clé publique (octets 0-19). Le quote est
//!    vérifié localement selon DCAP (crate `dcap-qvl`) : signature ECDSA du quote et du QE,
//!    chaîne de certificats PCK jusqu'à la racine Intel (épinglée dans le crate), CRL, TCB Info
//!    et identité du QE signées par Intel (collatérale récupérée auprès d'Intel PCS, voir
//!    `venice::tdx_collateral`), statut TCB. Les liaisons sont lues dans le rapport ainsi
//!    authentifié. Les résultats de vérification de Venice restent exigés en plus (refus par
//!    défaut), mais la confiance ne repose plus sur eux seuls.
//!
//!    Limite connue : les mesures (MRTD, RTMR0-3) ne sont pas épinglées. Venice ne publie pas
//!    de valeurs de référence ; elles dépendent de l'image dstack de Phala et changent à chaque
//!    mise à jour. Un quote authentique prouve donc « une TD Intel TDX à jour, hors debug, qui
//!    détient cette clé », pas « tel logiciel précis ». Les mesures sont conservées dans
//!    `Attestation` pour inspection.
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
    /// Statut TCB établi par la vérification DCAP locale (`UpToDate` ou `SWHardeningNeeded`).
    /// `None` uniquement avec l'enclave simulée des builds de développement.
    pub tcb_status: Option<String>,
    /// Avis de sécurité Intel associés au statut TCB (INTEL-SA-…).
    pub advisory_ids: Vec<String>,
    /// Mesures de la TD (hexadécimal) : MRTD puis RTMR0-3. Non épinglées (voir l'en-tête du module).
    pub mr_td: String,
    pub rtmrs: Vec<String>,
}

/// Collatérale DCAP (CRL, TCB Info, identité du QE, chaîne PCK) d'un quote.
pub use dcap_qvl::QuoteCollateralV3 as Collateral;

/// Façon de contrôler l'authenticité du quote TDX.
pub enum QuoteCheck<'a> {
    /// Vérification DCAP locale complète avec la collatérale fournie, à l'instant `now`
    /// (secondes Unix).
    Dcap { collateral: &'a Collateral, now: u64 },
    /// Quote NON authentifié : seules les liaisons sont contrôlées. Réservé à l'enclave simulée
    /// des tests ; la variante n'existe pas dans les builds de production.
    #[cfg(any(test, debug_assertions))]
    InsecureUnverified,
}

/// Builds de développement : `VENICE_DESKTOP_E2E_INSECURE_DCAP=1` (posé par le harnais E2E)
/// désactive la vérification DCAP pour l'enclave simulée, dont le quote n'est pas signé.
#[cfg(debug_assertions)]
pub fn insecure_dcap_bypass() -> bool {
    std::env::var("VENICE_DESKTOP_E2E_INSECURE_DCAP").is_ok_and(|v| v == "1")
}

/// Champs du rapport de la TD utilisés pour les contrôles.
struct TdReport {
    report_data: [u8; 64],
    td_attributes: [u8; 8],
    mr_td: [u8; 48],
    rtmrs: [[u8; 48]; 4],
}

impl TdReport {
    fn from_dcap(r: &dcap_qvl::quote::TDReport10) -> Self {
        Self {
            report_data: r.report_data,
            td_attributes: r.td_attributes,
            mr_td: r.mr_td,
            rtmrs: [r.rt_mr0, r.rt_mr1, r.rt_mr2, r.rt_mr3],
        }
    }
}

/// Résultat DCAP retenu : statut TCB et avis de sécurité.
struct Tcb {
    status: String,
    advisory_ids: Vec<String>,
}

/// Politique d'acceptation du statut TCB.
///
/// - `UpToDate` : accepté.
/// - `SWHardeningNeeded` : accepté. La plateforme (microcode, module TDX) est à jour ; Intel
///   signale seulement des atténuations logicielles à appliquer dans la TD, que DCAP ne peut de
///   toute façon pas constater. Le refuser couperait l'E2EE à chaque nouvel avis Intel sans gain
///   vérifiable ; les avis sont conservés dans `Attestation::advisory_ids`.
/// - Tout le reste (`OutOfDate`, `ConfigurationNeeded`, `TDRelaunchAdvised`, `Revoked`…) : refusé,
///   sans délai de grâce.
///
/// Les indicateurs du certificat PCK « plateforme dynamique », « clés en cache » et « SMT » sont
/// tolérés : ils décrivent les serveurs multi-sockets des clouds et ne sont pas des défauts de TCB.
fn tcb_policy(now: u64) -> dcap_qvl::QuotePolicy {
    dcap_qvl::QuotePolicy::strict(now)
        .allow_status(dcap_qvl::TcbStatus::SWHardeningNeeded)
        .allow_dynamic_platform(true)
        .allow_cached_keys(true)
        .allow_smt(true)
}

/// Vérification DCAP locale du quote : signatures, chaîne PCK jusqu'à la racine Intel, CRL,
/// collatérale signée par Intel et non expirée, statut TCB, TD hors debug.
fn verify_dcap(quote: &[u8], collateral: &Collateral, now: u64) -> R<(TdReport, Tcb)> {
    let claims = dcap_qvl::verify::QuoteVerifier::new_prod()
        .verify_with_policy(quote, collateral.clone(), now, &tcb_policy(now))
        .map_err(|e| format!("vérification DCAP du quote TDX refusée : {e:#}"))?;
    if claims.tee_type != 0x81 {
        return Err("le quote vérifié n'est pas un quote Intel TDX".into());
    }
    let report = claims.report.as_td10().ok_or("le quote vérifié ne contient pas de rapport de TD")?;
    Ok((TdReport::from_dcap(report), Tcb { status: format!("{:?}", claims.tcb.status), advisory_ids: claims.tcb.advisory_ids }))
}

/// Lecture brute (non authentifiée) d'un quote TDX v4 : enclave simulée des tests uniquement.
#[cfg(any(test, debug_assertions))]
fn td_report_unverified(quote: &[u8]) -> R<TdReport> {
    const TDX_BODY: usize = 48;
    let field = |off: usize, len: usize| &quote[TDX_BODY + off..TDX_BODY + off + len];
    if quote.len() < TDX_BODY + 584 {
        return Err("quote TDX trop court".into());
    }
    if u32::from_le_bytes(quote[4..8].try_into().unwrap()) != 0x81 {
        return Err("le quote n'est pas un quote Intel TDX".into());
    }
    let arr48 = |off: usize| -> [u8; 48] { field(off, 48).try_into().unwrap() };
    Ok(TdReport {
        report_data: field(520, 64).try_into().unwrap(),
        td_attributes: field(120, 8).try_into().unwrap(),
        mr_td: arr48(136),
        rtmrs: [arr48(328), arr48(376), arr48(424), arr48(472)],
    })
}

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

/// Quote TDX brut de l'attestation (hexadécimal ou base64).
pub fn attestation_quote(v: &Value) -> R<Vec<u8>> {
    decode_quote(v["intel_quote"].as_str().ok_or("aucun quote TDX dans l'attestation")?)
}

/// Vérifie l'attestation et renvoie la clé publique de l'enclave.
///
/// Avec `QuoteCheck::Dcap`, le quote est authentifié localement (voir `verify_dcap`) et les
/// liaisons (nonce, clé) sont lues dans le rapport authentifié. Les contrôles de Venice
/// (`verified`, `server_verification`) restent exigés, présents et positifs, en plus.
pub fn verify_attestation(v: &Value, nonce: &[u8; 32], model: &str, check: QuoteCheck) -> R<(PublicKey, Attestation)> {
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
    let quote = attestation_quote(v)?;
    let (td, tcb) = match check {
        QuoteCheck::Dcap { collateral, now } => {
            let (td, tcb) = verify_dcap(&quote, collateral, now)?;
            (td, Some(tcb))
        }
        #[cfg(any(test, debug_assertions))]
        QuoteCheck::InsecureUnverified => (td_report_unverified(&quote)?, None),
    };
    let debug = td.td_attributes[0] & 1 != 0;
    if debug {
        errors.push("l'enclave tourne en mode DEBUG : elle n'est pas digne de confiance".into());
    }
    let report = &td.report_data;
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
    let (tcb_status, advisory_ids) = tcb.map_or((None, Vec::new()), |t| (Some(t.status), t.advisory_ids));
    Ok((
        model_key,
        Attestation {
            model: model.to_owned(),
            nonce_bound,
            key_bound,
            debug,
            server_verified: v["verified"].as_bool(),
            tee_provider: v["tee_provider"].as_str().map(str::to_owned),
            tcb_status,
            advisory_ids,
            mr_td: hex(&td.mr_td),
            rtmrs: td.rtmrs.iter().map(|m| hex(m)).collect(),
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

    /// Quote TDX minimal (non signé) : en-tête (type 0x81), attributs, REPORTDATA.
    fn fake_quote(report: &[u8; 64], debug: bool) -> String {
        const TD_ATTRIBUTES: usize = 48 + 120;
        const REPORT_DATA: usize = 48 + 520;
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
        let (pk, a) = verify_attestation(&ok, &n, "e2ee-m", QuoteCheck::InsecureUnverified).unwrap();
        assert_eq!(pk, enclave.public_key());
        assert!(a.nonce_bound && a.key_bound && !a.debug);
        // Mode debug, autre nonce, autre clé, autre modèle : refusés.
        let debug = json!({ "signing_key": key, "intel_quote": fake_quote(&report, true) });
        assert!(verify_attestation(&debug, &n, "e2ee-m", QuoteCheck::InsecureUnverified).unwrap_err().contains("DEBUG"));
        assert!(verify_attestation(&ok, &nonce(), "e2ee-m", QuoteCheck::InsecureUnverified).is_err());
        let other = hex(&uncompressed(&SecretKey::random(&mut OsRng).public_key()));
        let wrong_key = json!({ "signing_key": other, "intel_quote": fake_quote(&report, false) });
        assert!(verify_attestation(&wrong_key, &n, "e2ee-m", QuoteCheck::InsecureUnverified).unwrap_err().contains("liée"));
        assert!(verify_attestation(&ok, &n, "autre", QuoteCheck::InsecureUnverified).is_err());
        let failed = json!({ "signing_key": key, "intel_quote": fake_quote(&report, false), "server_verification": { "tdx": { "valid": false } } });
        assert!(verify_attestation(&failed, &n, "e2ee-m", QuoteCheck::InsecureUnverified).is_err());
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
            verify_attestation(&v, &n, "e2ee-m", QuoteCheck::InsecureUnverified)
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
            tcb_status: None,
            advisory_ids: vec![],
            mr_td: String::new(),
            rtmrs: vec![],
        });
        assert_eq!(s.decrypt("\n\n").unwrap(), "\n\n");
        assert!(s.decrypt("texte en clair").is_err());
        assert!(s.fresh("m") && !s.fresh("autre"));
    }

    // ---------------------------------------------------------- DCAP (quote Venice réel)

    /// Attestation réelle de Venice (quote TDX signé par une plateforme Intel) et collatérale
    /// Intel PCS capturées ensemble (`capture_e2ee_fixture` dans venice.rs), avec l'instant de
    /// la capture : la vérification est rejouée hors ligne, à cet instant.
    fn fixture() -> (Value, Collateral, u64) {
        let v: Value = serde_json::from_str(include_str!("../fixtures/e2ee/venice-attestation.json")).unwrap();
        let c: Value = serde_json::from_str(include_str!("../fixtures/e2ee/intel-collateral.json")).unwrap();
        let collateral = serde_json::from_value(c["collateral"].clone()).unwrap();
        (v, collateral, c["now"].as_u64().unwrap())
    }

    fn fixture_nonce(v: &Value) -> [u8; 32] {
        unhex(v["nonce"].as_str().unwrap()).unwrap().try_into().unwrap()
    }

    #[test]
    fn real_venice_quote_passes_dcap() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap();
        let (pk, a) = verify_attestation(&v, &n, model, QuoteCheck::Dcap { collateral: &collateral, now }).unwrap();
        assert!(a.nonce_bound && a.key_bound && !a.debug);
        assert_eq!(a.tcb_status.as_deref(), Some("UpToDate"));
        assert_eq!(hex(&uncompressed(&pk)), v["signing_public_key"].as_str().unwrap());
        // Mesures lues dans le rapport authentifié : identiques à celles annoncées par Venice.
        let m = &v["server_verification"]["tdx"]["measurements"];
        assert_eq!(a.mr_td, m["mrtd"].as_str().unwrap());
        for (i, r) in a.rtmrs.iter().enumerate() {
            assert_eq!(r, m[format!("rtmr{i}")].as_str().unwrap());
        }
        // La lecture brute (enclave simulée) donne les mêmes champs sur un vrai quote v4.
        let (_, raw) = verify_attestation(&v, &n, model, QuoteCheck::InsecureUnverified).unwrap();
        assert_eq!((raw.mr_td, raw.rtmrs), (a.mr_td, a.rtmrs));
    }

    #[test]
    fn forged_quotes_are_rejected_by_dcap() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap().to_owned();
        let dcap = |v: &Value, now: u64| verify_attestation(v, &n, &model, QuoteCheck::Dcap { collateral: &collateral, now });
        let quote = attestation_quote(&v).unwrap();
        let with_quote = |q: &[u8]| {
            let mut f = v.clone();
            f["intel_quote"] = Value::String(hex(q));
            f
        };
        // Quote de l'enclave simulée (liaisons correctes, aucune signature) : refusé.
        let enclave = SecretKey::random(&mut OsRng);
        let mut report = [0u8; 64];
        report[..20].copy_from_slice(&eth_address(&enclave.public_key()));
        report[32..].copy_from_slice(&n);
        let mut fake = v.clone();
        fake["intel_quote"] = Value::String(fake_quote(&report, false));
        fake["signing_public_key"] = Value::String(hex(&uncompressed(&enclave.public_key())));
        fake.as_object_mut().unwrap().remove("signing_address");
        assert!(verify_attestation(&fake, &n, &model, QuoteCheck::InsecureUnverified).is_ok());
        assert!(dcap(&fake, now).unwrap_err().contains("DCAP"));
        // REPORTDATA modifié (clé de l'attaquant substituée) : la signature ne couvre plus le rapport.
        let mut forged = quote.clone();
        forged[48 + 520..48 + 520 + 20].copy_from_slice(&eth_address(&enclave.public_key()));
        let mut swapped = with_quote(&forged);
        swapped["signing_public_key"] = fake["signing_public_key"].clone();
        swapped.as_object_mut().unwrap().remove("signing_address");
        assert!(dcap(&swapped, now).unwrap_err().contains("DCAP"));
        // Mesure modifiée, signature altérée, quote tronqué : refusés.
        let mut mrtd = quote.clone();
        mrtd[48 + 136] ^= 1;
        assert!(dcap(&with_quote(&mrtd), now).unwrap_err().contains("DCAP"));
        let mut sig = quote.clone();
        sig[48 + 584 + 4 + 10] ^= 1;
        assert!(dcap(&with_quote(&sig), now).unwrap_err().contains("DCAP"));
        assert!(dcap(&with_quote(&quote[..1000]), now).is_err());
        // Collatérale expirée (un an plus tard) ou TCB Info altérée : refusées.
        assert!(dcap(&v, now + 365 * 86_400).unwrap_err().contains("DCAP"));
        let mut bad = collateral.clone();
        bad.tcb_info = bad.tcb_info.replacen("UpToDate", "UpToDatE", 1);
        assert!(verify_attestation(&v, &n, &model, QuoteCheck::Dcap { collateral: &bad, now }).unwrap_err().contains("DCAP"));
        // Le quote authentique passe toujours avec la collatérale d'origine.
        assert!(dcap(&v, now).is_ok());
    }

    /// Positions dans un quote TDX v4 : fin des données signées par l'attestation (en-tête,
    /// rapport de TD, signature, clé d'attestation, rapport et signature du QE, données
    /// d'authentification du QE), puis chaîne PCK au format PEM.
    const QE_AUTH_END: usize = 48 + 584 + 4 + 64 + 64 + 6 + 384 + 64 + 2 + 32;

    #[test]
    fn every_signed_byte_of_the_quote_is_authenticated() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap();
        let quote = attestation_quote(&v).unwrap();
        // Données d'authentification du QE de 32 octets, puis chaîne PCK (type 5).
        assert_eq!(u16::from_le_bytes([quote[QE_AUTH_END - 34], quote[QE_AUTH_END - 33]]), 32);
        assert_eq!(u16::from_le_bytes([quote[QE_AUTH_END], quote[QE_AUTH_END + 1]]), 5);
        let mut accepted = Vec::new();
        for i in 0..QE_AUTH_END + 6 {
            let mut q = quote.clone();
            q[i] ^= 0x01;
            let mut f = v.clone();
            f["intel_quote"] = Value::String(hex(&q));
            if verify_attestation(&f, &n, model, QuoteCheck::Dcap { collateral: &collateral, now }).is_ok() {
                accepted.push(i);
            }
        }
        // Seuls les champs de mise en forme, couverts par aucune signature dans DCAP lui-même,
        // peuvent changer sans refus : taille des données d'authentification (632..636) et
        // types des données de certification (764..766, et 1252..1254 quand la collatérale
        // fournit la chaîne PCK). Ils ne changent ni le rapport, ni les clés, ni la chaîne.
        let framing = |i: &usize| (632..636).contains(i) || (764..766).contains(i) || (QE_AUTH_END..QE_AUTH_END + 2).contains(i);
        assert!(accepted.iter().all(framing), "octets modifiables sans refus : {accepted:?}");
        // Sans chaîne PCK dans la collatérale, le type de celle du quote est contrôlé aussi.
        let mut c = collateral.clone();
        c.pck_certificate_chain = None;
        for i in QE_AUTH_END..QE_AUTH_END + 2 {
            let mut f = v.clone();
            let mut q = quote.clone();
            q[i] ^= 0x01;
            f["intel_quote"] = Value::String(hex(&q));
            assert!(verify_attestation(&f, &n, model, QuoteCheck::Dcap { collateral: &c, now }).is_err());
        }
    }

    #[test]
    fn tampered_collateral_or_chain_is_rejected() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap().to_owned();
        let check = |c: &Collateral, now: u64| verify_attestation(&v, &n, &model, QuoteCheck::Dcap { collateral: c, now });
        assert!(check(&collateral, now).is_ok());
        // Un caractère base64 modifié dans le premier certificat d'une chaîne PEM (corps ou
        // signature). Le dernier certificat (racine) n'est pas lu : la racine Intel est épinglée.
        let flip_pem = |pem: &str, at: f64| -> String {
            let mut b = pem.as_bytes().to_vec();
            let first = pem.find("-----END CERTIFICATE-----").unwrap();
            let mut i = 30 + ((first - 30) as f64 * at) as usize;
            while !b[i].is_ascii_alphanumeric() {
                i += 1;
            }
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            String::from_utf8(b).unwrap()
        };
        let chain = collateral.pck_certificate_chain.clone().unwrap();
        for at in [0.05, 0.2, 0.5, 0.8, 0.97] {
            let mut c = collateral.clone();
            c.pck_certificate_chain = Some(flip_pem(&chain, at));
            assert!(check(&c, now).is_err(), "chaîne PCK modifiée à {at}");
            let mut c = collateral.clone();
            c.tcb_info_issuer_chain = flip_pem(&collateral.tcb_info_issuer_chain, at);
            assert!(check(&c, now).is_err(), "chaîne TCB Info modifiée à {at}");
            let mut c = collateral.clone();
            c.qe_identity_issuer_chain = flip_pem(&collateral.qe_identity_issuer_chain, at);
            assert!(check(&c, now).is_err(), "chaîne identité QE modifiée à {at}");
        }
        // Chaîne PCK absente de la collatérale : celle du quote est utilisée, et suffit.
        let mut c = collateral.clone();
        c.pck_certificate_chain = None;
        assert!(check(&c, now).is_ok());
        // Chaîne PCK d'une autre autorité (chaîne de la CRL, sans certificat PCK) : refusée.
        c.pck_certificate_chain = Some(collateral.pck_crl_issuer_chain.clone());
        assert!(check(&c, now).is_err());
        // Signatures et contenus signés par Intel : un octet suffit.
        let mut c = collateral.clone();
        c.tcb_info_signature[10] ^= 1;
        assert!(check(&c, now).is_err());
        let mut c = collateral.clone();
        c.qe_identity_signature[40] ^= 1;
        assert!(check(&c, now).is_err());
        let mut c = collateral.clone();
        c.qe_identity = c.qe_identity.replacen("\"isvprodid\":2", "\"isvprodid\":3", 1);
        assert_ne!(c.qe_identity, collateral.qe_identity);
        assert!(check(&c, now).is_err());
        for crl in [0, 1] {
            let mut c = collateral.clone();
            let bytes = if crl == 0 { &mut c.pck_crl } else { &mut c.root_ca_crl };
            let i = bytes.len() - 20;
            bytes[i] ^= 1;
            assert!(check(&c, now).is_err(), "CRL {crl} modifiée");
        }
        // Collatérale pas encore valide (un an avant) ou expirée (un an après).
        assert!(check(&collateral, now - 365 * 86_400).unwrap_err().contains("DCAP"));
        assert!(check(&collateral, 0).is_err());
        assert!(check(&collateral, now + 365 * 86_400).unwrap_err().contains("DCAP"));
    }

    #[test]
    fn real_quote_cannot_be_replayed_or_relabelled() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap().to_owned();
        let dcap = |v: &Value, n: &[u8; 32], model: &str| verify_attestation(v, n, model, QuoteCheck::Dcap { collateral: &collateral, now });
        // Rejeu de l'attestation capturée pour une nouvelle requête (nouveau nonce) : la
        // réponse JSON peut être réécrite, pas le REPORTDATA signé.
        let fresh = nonce();
        let mut replay = v.clone();
        replay["nonce"] = Value::String(hex(&fresh));
        assert!(dcap(&replay, &fresh, &model).unwrap_err().contains("REPORTDATA"));
        assert!(dcap(&v, &fresh, &model).is_err());
        // Autre modèle demandé que celui de l'attestation.
        assert!(dcap(&v, &n, "e2ee-autre-modele").unwrap_err().contains("autre modèle"));
        // Clé de l'attaquant annoncée à la place de celle liée au quote.
        let attacker = SecretKey::random(&mut OsRng);
        let mut swapped = v.clone();
        swapped["signing_public_key"] = Value::String(hex(&uncompressed(&attacker.public_key())));
        swapped["signing_address"] = Value::String(format!("0x{}", hex(&eth_address(&attacker.public_key()))));
        assert!(dcap(&swapped, &n, &model).unwrap_err().contains("liée"));
        // Adresse annoncée qui ne correspond pas à la clé.
        let mut addr = v.clone();
        addr["signing_address"] = Value::String(format!("0x{}", hex(&eth_address(&attacker.public_key()))));
        assert!(dcap(&addr, &n, &model).is_err());
        // Résultats de Venice négatifs ou absents, même avec un quote authentique.
        for (k, x) in [("verified", json!(false)), ("verified", Value::Null), ("verified", json!(1))] {
            let mut f = v.clone();
            f[k] = x;
            assert!(dcap(&f, &n, &model).is_err());
        }
        let mut f = v.clone();
        f["server_verification"]["tdx"]["signatureValid"] = json!(false);
        assert!(dcap(&f, &n, &model).is_err());
        f["server_verification"]["tdx"].as_object_mut().unwrap().remove("signatureValid");
        assert!(dcap(&f, &n, &model).is_err());
        // Quote en base64 (standard et URL-safe) : même résultat que l'hexadécimal.
        use base64::Engine;
        let quote = attestation_quote(&v).unwrap();
        for b64 in [base64::engine::general_purpose::STANDARD.encode(&quote), base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&quote)] {
            let mut f = v.clone();
            f["intel_quote"] = Value::String(b64);
            assert!(dcap(&f, &n, &model).is_ok());
        }
    }

    #[test]
    fn malformed_attestations_are_errors() {
        let (v, collateral, now) = fixture();
        let n = fixture_nonce(&v);
        let model = v["model"].as_str().unwrap().to_owned();
        let quote = attestation_quote(&v).unwrap();
        let with = |k: &str, x: Value| {
            let mut f = v.clone();
            if x.is_null() {
                f.as_object_mut().unwrap().remove(k);
            } else {
                f[k] = x;
            }
            verify_attestation(&f, &n, &model, QuoteCheck::Dcap { collateral: &collateral, now })
        };
        // Quote absent, d'un autre type, ni hex ni base64, vide, tronqué, surdimensionné.
        assert!(with("intel_quote", Value::Null).unwrap_err().contains("aucun quote"));
        assert!(with("intel_quote", json!(42)).is_err());
        assert!(with("intel_quote", json!("zz!!")).unwrap_err().contains("ni hexadécimal ni base64"));
        assert!(with("intel_quote", json!("é".repeat(64))).is_err());
        assert!(with("intel_quote", json!("")).is_err());
        // Fin des données utiles : 636 + taille déclarée ; le reste est un remplissage de zéros
        // (dstack complète le quote), non lu et sans effet.
        let end = 636 + u32::from_le_bytes(quote[632..636].try_into().unwrap()) as usize;
        assert!(end < quote.len() && quote[end..].iter().all(|&b| b == 0));
        assert!(with("intel_quote", json!(hex(&quote[..end]))).is_ok());
        for len in [1, 47, 48, 631, 632, 636, 1000, QE_AUTH_END, quote.len() / 2, end - 1] {
            assert!(with("intel_quote", json!(hex(&quote[..len]))).is_err(), "quote tronqué à {len}");
        }
        assert!(with("intel_quote", json!(hex(&vec![0xab; 64 * 1024]))).is_err());
        // Octets ajoutés après le quote : ignorés par l'analyseur (ni signés, ni lus) ; le
        // rapport authentifié est inchangé, donc pas de contournement possible.
        let mut padded = quote.clone();
        padded.extend_from_slice(&[0xee; 4096]);
        let (_, a) = with("intel_quote", json!(hex(&padded))).unwrap();
        assert_eq!(a.tcb_status.as_deref(), Some("UpToDate"));
        let mut huge_len = quote.clone();
        huge_len[QE_AUTH_END + 2..QE_AUTH_END + 6].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(with("intel_quote", json!(hex(&huge_len))).is_err());
        // Clé de l'enclave absente, non hexadécimale, hors courbe, compressée d'une autre clé.
        let mut f = v.clone();
        f.as_object_mut().unwrap().remove("signing_public_key");
        assert!(verify_attestation(&f, &n, &model, QuoteCheck::Dcap { collateral: &collateral, now }).is_err());
        assert!(with("signing_public_key", json!("xyz")).is_err());
        assert!(with("signing_public_key", json!(format!("04{}", "11".repeat(64)))).is_err());
        assert!(with("signing_public_key", json!(42)).is_err());
        // Nonce non hexadécimal ou d'un autre type.
        assert!(with("nonce", json!("pas-un-nonce")).is_err());
        assert!(with("nonce", json!(7)).is_err());
        assert!(with("model", json!(["e2ee"])).is_err());
    }

    #[test]
    fn tcb_policy_is_enforced_by_the_verifier() {
        // La plateforme réelle a les indicateurs PCK « SMT », « plateforme dynamique »,
        // « clés en cache » : la politique stricte par défaut la refuse, la nôtre l'accepte.
        // Preuve que la politique passée à `verify_with_policy` est bien appliquée.
        let (v, collateral, now) = fixture();
        let quote = attestation_quote(&v).unwrap();
        let verifier = dcap_qvl::verify::QuoteVerifier::new_prod();
        assert!(verifier.verify_with_policy(&quote, collateral.clone(), now, &dcap_qvl::QuotePolicy::strict(now)).is_err());
        let ok = verifier.verify_with_policy(&quote, collateral.clone(), now, &tcb_policy(now)).unwrap();
        assert_eq!(format!("{:?}", ok.tcb.status), "UpToDate");
        // Un avis Intel refusé par la politique est bien bloquant (aucun avis ici : passe).
        assert!(ok.tcb.advisory_ids.is_empty());
        // Aucune grâce : une plateforme `OutOfDate` serait refusée quelle que soit sa date.
        assert!(!tcb_policy(now).is_status_acceptable(dcap_qvl::TcbStatus::OutOfDate));
    }

    #[test]
    fn tcb_policy_accepts_only_current_platforms() {
        use dcap_qvl::TcbStatus::*;
        let p = tcb_policy(0);
        assert!(p.is_status_acceptable(UpToDate) && p.is_status_acceptable(SWHardeningNeeded));
        for s in [OutOfDate, OutOfDateConfigurationNeeded, ConfigurationNeeded, ConfigurationAndSWHardeningNeeded, TDRelaunchAdvised, TDRelaunchAdvisedConfigurationNeeded, Revoked] {
            assert!(!p.is_status_acceptable(s), "{s:?}");
        }
    }
}
