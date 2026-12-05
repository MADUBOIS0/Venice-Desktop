//! Chiffrement des données locales (conversations, projets, configuration MCP) :
//! XChaCha20-Poly1305 avec une clé de 256 bits gardée dans le trousseau du système.
//! Les fichiers non chiffrés restent lisibles (migration transparente).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use base64::Engine;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

type R<T> = Result<T, String>;

const MAGIC: &[u8] = b"MDENC1\n";
const NONCE_LEN: usize = 24;
const KEYRING_SERVICE: &str = "dev.r0mish.venice-desktop";
const KEYRING_USER: &str = "data-key";

/// Chiffrement actif pour les écritures (réglage + clé disponible).
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Chiffrement exigé par les réglages : si la clé manque (trousseau verrouillé…), les écritures
/// de données personnelles échouent au lieu de passer en clair.
static REQUIRED: AtomicBool = AtomicBool::new(false);
/// Reprise paresseuse autorisée à créer une clé (aucune donnée déjà chiffrée avec une autre).
static MAY_CREATE: AtomicBool = AtomicBool::new(false);
/// Clé en mémoire, pour ne pas solliciter le trousseau à chaque écriture.
static KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);
/// Clé devenue disponible après coup (trousseau déverrouillé après le démarrage) : les fichiers
/// restés en clair sont à rechiffrer (voir `take_reseal_pending`).
static RESEAL_PENDING: AtomicBool = AtomicBool::new(false);

pub fn is_sealed(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

pub fn seal(plain: &[u8], key: &[u8; 32]) -> R<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ct = cipher.encrypt(&nonce, plain).map_err(|_| "Chiffrement impossible".to_string())?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open(data: &[u8], key: &[u8; 32]) -> R<Vec<u8>> {
    let body = data.strip_prefix(MAGIC).ok_or("Fichier non chiffré")?;
    if body.len() < NONCE_LEN {
        return Err("Fichier chiffré tronqué".into());
    }
    let (nonce, ct) = body.split_at(NONCE_LEN);
    XChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(XNonce::from_slice(nonce), ct)
        .map_err(|_| "Déchiffrement impossible : clé incorrecte ou fichier altéré".into())
}

fn entry() -> R<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())
}

fn decode_key(b64: &str) -> R<[u8; 32]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| "Clé invalide (base64 attendu)".to_string())?;
    bytes.try_into().map_err(|_| "Clé invalide (256 bits attendus)".into())
}

fn encode_key(key: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(key)
}

/// Clé du trousseau ; créée si absente et `create`.
pub fn key(create: bool) -> R<Option<[u8; 32]>> {
    if let Some(k) = *KEY.lock().unwrap() {
        return Ok(Some(k));
    }
    let e = entry()?;
    let k = match e.get_password() {
        Ok(s) => decode_key(&s)?,
        Err(keyring::Error::NoEntry) if create => {
            let k: [u8; 32] = XChaCha20Poly1305::generate_key(&mut OsRng).into();
            e.set_password(&encode_key(&k)).map_err(|e| format!("Trousseau du système indisponible : {e}"))?;
            k
        }
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(err) => return Err(format!("Trousseau du système indisponible : {err}")),
    };
    *KEY.lock().unwrap() = Some(k);
    Ok(Some(k))
}

/// Active ou non le chiffrement des écritures. Renvoie une erreur si la clé ne peut pas être obtenue.
pub fn set_enabled(on: bool) -> R<()> {
    if on {
        key(true)?;
    }
    ENABLED.store(on, Ordering::SeqCst);
    // L'appelant convertit lui-même les fichiers (`reseal_all`) : plus de rechiffrement en attente.
    RESEAL_PENDING.store(false, Ordering::SeqCst);
    Ok(())
}

/// Un rechiffrement est-il en attente (clé obtenue après coup par `encode`) ? Renvoie `true` une
/// seule fois, et seulement si le chiffrement est toujours actif : un rechiffrement avec le
/// chiffrement désactivé déchiffrerait tout.
pub fn take_reseal_pending() -> bool {
    RESEAL_PENDING.swap(false, Ordering::SeqCst) && enabled()
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Exige (ou non) le chiffrement des écritures, indépendamment de la disponibilité de la clé.
/// `may_create` : une nouvelle clé peut être créée si le trousseau n'en contient pas
/// (uniquement quand aucune donnée n'est déjà chiffrée).
pub fn set_required(on: bool, may_create: bool) {
    MAY_CREATE.store(on && may_create, Ordering::SeqCst);
    REQUIRED.store(on, Ordering::SeqCst);
}

fn required() -> bool {
    REQUIRED.load(Ordering::SeqCst)
}

/// Dernière erreur d'activation (trousseau indisponible…), affichée dans les réglages.
pub static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub enabled: bool,
    pub has_key: bool,
    pub error: Option<String>,
}

pub fn status() -> Status {
    Status {
        enabled: enabled(),
        has_key: matches!(key(false), Ok(Some(_))),
        error: LAST_ERROR.lock().unwrap().clone(),
    }
}

/// Clé encodée, pour la sauvegarde de récupération.
pub fn export_key() -> R<String> {
    key(false)?.map(|k| encode_key(&k)).ok_or_else(|| "Aucune clé de chiffrement".into())
}

/// Vérifie qu'une clé candidate ouvre au moins un des fichiers chiffrés existants (`probes`),
/// sans rien modifier. Un seul fichier altéré ou chiffré avec une autre clé ne doit pas bloquer
/// la restauration de la bonne clé ; une clé erronée n'en ouvre aucun (chiffrement authentifié).
/// Données mélangées (fichiers de deux clés) : la clé actuelle (`current`, lue seulement si
/// besoin) n'est pas remplacée par une clé qui ouvre moins de fichiers qu'elle.
fn check_candidate(k: &[u8; 32], probes: &[Vec<u8>], current: impl FnOnce() -> Option<[u8; 32]>) -> R<()> {
    // Aucune donnée chiffrée : rien à vérifier.
    if probes.is_empty() {
        return Ok(());
    }
    let opened = |k: &[u8; 32]| probes.iter().filter(|data| open(data, k).is_ok()).count();
    let n = opened(k);
    if n == 0 {
        return Err("Cette clé ne déchiffre pas vos données (clé incorrecte ou d'un autre appareil) : la clé actuelle est conservée".into());
    }
    match current() {
        Some(c) if c != *k && opened(&c) > n => {
            Err("La clé actuelle déchiffre davantage de vos données que celle-ci : elle est conservée".into())
        }
        _ => Ok(()),
    }
}

/// Restaure une clé sauvegardée (nouvel ordinateur, trousseau réinitialisé…).
/// `probes` : des fichiers chiffrés existants ; la clé doit en ouvrir un AVANT de remplacer celle
/// du trousseau, sinon une clé erronée rendrait toutes les données définitivement illisibles.
pub fn import_key(b64: &str, probes: &[Vec<u8>]) -> R<()> {
    let k = decode_key(b64)?;
    check_candidate(&k, probes, || key(false).ok().flatten())?;
    entry()?.set_password(&encode_key(&k)).map_err(|e| format!("Trousseau du système indisponible : {e}"))?;
    *KEY.lock().unwrap() = Some(k);
    Ok(())
}

/// Contenu en clair d'un fichier lu sur disque (chiffré ou non).
pub fn decode(data: Vec<u8>) -> R<Vec<u8>> {
    if !is_sealed(&data) {
        return Ok(data);
    }
    let k = key(false)?.ok_or("Données chiffrées, mais la clé est absente du trousseau : restaurez votre clé de récupération dans les réglages")?;
    open(&data, &k)
}

const KEY_UNAVAILABLE: &str =
    "Chiffrement exigé mais clé indisponible (trousseau verrouillé ou absent) : rien n'est écrit en clair. Déverrouillez le trousseau ou restaurez votre clé de récupération.";

/// Contenu à écrire sur disque (chiffré si actif). Si le chiffrement est exigé mais n'a pas pu
/// être activé, la clé est redemandée ; à défaut, erreur : jamais d'écriture en clair.
pub fn encode(plain: &[u8]) -> R<Vec<u8>> {
    let k = if enabled() {
        key(true)?.ok_or("Clé de chiffrement indisponible")?
    } else if required() {
        let k = key(MAY_CREATE.load(Ordering::SeqCst))
            .map_err(|e| format!("{KEY_UNAVAILABLE} ({e})"))?
            .ok_or(KEY_UNAVAILABLE)?;
        // Clé enfin disponible : les écritures suivantes sont chiffrées directement, et les
        // fichiers restés en clair le seront à la prochaine opération du stockage, sans attendre
        // le prochain démarrage (appelé ici sous le verrou du stockage : pas de rechiffrement direct).
        if !ENABLED.swap(true, Ordering::SeqCst) {
            RESEAL_PENDING.store(true, Ordering::SeqCst);
        }
        *LAST_ERROR.lock().unwrap() = None;
        k
    } else {
        return Ok(plain.to_vec());
    };
    seal_checked(plain, &k)
}

/// Chiffre puis vérifie le résultat avant écriture.
fn seal_checked(plain: &[u8], k: &[u8; 32]) -> R<Vec<u8>> {
    let sealed = seal(plain, k)?;
    // Vérification avant écriture : on ne remplace jamais un fichier par un contenu illisible.
    if open(&sealed, k)? != plain {
        return Err("Vérification du chiffrement échouée".into());
    }
    Ok(sealed)
}

/// Les tests qui modifient l'état global (clé en cache, chiffrement actif/exigé), ici comme dans
/// `storage`, s'exécutent l'un après l'autre sous ce verrou et le remettent à zéro.
#[cfg(test)]
pub(crate) static TEST_STATE: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn test_reset() {
    ENABLED.store(false, Ordering::SeqCst);
    set_required(false, false);
    *KEY.lock().unwrap() = None;
    *LAST_ERROR.lock().unwrap() = None;
    RESEAL_PENDING.store(false, Ordering::SeqCst);
}

/// Tests : clé en cache (sans trousseau) et chiffrement actif ou non.
#[cfg(test)]
pub(crate) fn test_set_key(k: Option<[u8; 32]>, enabled: bool) {
    *KEY.lock().unwrap() = k;
    ENABLED.store(enabled, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_tamper() {
        let k = [7u8; 32];
        let sealed = seal(b"{\"title\":\"secret\"}", &k).unwrap();
        assert!(is_sealed(&sealed));
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(open(&sealed, &k).unwrap(), b"{\"title\":\"secret\"}");
        // Deux chiffrements du même contenu diffèrent (nonce aléatoire).
        assert_ne!(seal(b"x", &k).unwrap(), seal(b"x", &k).unwrap());
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open(&bad, &k).is_err());
        assert!(open(&sealed, &[8u8; 32]).is_err());
        assert!(!is_sealed(b"{\"plain\":true}"));
        assert_eq!(decode(b"{}".to_vec()).unwrap(), b"{}");
    }

    #[test]
    fn key_encoding() {
        let k = [42u8; 32];
        assert_eq!(decode_key(&encode_key(&k)).unwrap(), k);
        assert!(decode_key("abc").is_err());
    }

    #[test]
    fn candidate_key_is_checked_before_import() {
        let good = [3u8; 32];
        let sealed = seal(b"{}", &good).unwrap();
        assert!(check_candidate(&good, std::slice::from_ref(&sealed), || None).is_ok());
        assert!(check_candidate(&good, &[], || None).is_ok());
        // Clé erronée : refusée avant tout accès au trousseau ou au cache.
        assert!(check_candidate(&[4u8; 32], std::slice::from_ref(&sealed), || unreachable!()).is_err());
        assert!(import_key(&encode_key(&[4u8; 32]), std::slice::from_ref(&sealed)).is_err());
        assert_ne!(*KEY.lock().unwrap(), Some([4u8; 32]));
        assert!(import_key("pas une clé", &[]).is_err());
    }

    /// Régression : la sonde était le seul plus petit fichier chiffré. S'il était altéré ou
    /// chiffré avec une autre clé, la bonne clé de récupération était refusée pour toujours.
    #[test]
    fn one_bad_probe_does_not_block_the_right_key() {
        let good = [3u8; 32];
        let mut corrupt = seal(b"{}", &good).unwrap();
        *corrupt.last_mut().unwrap() ^= 1;
        let truncated = MAGIC.to_vec();
        let foreign = seal(b"{}", &[8u8; 32]).unwrap();
        let mine = seal(b"{\"conversation\":1}", &good).unwrap();
        let probes = [truncated, corrupt, foreign, mine];
        assert!(check_candidate(&good, &probes, || None).is_ok());
        assert!(check_candidate(&good, &probes, || Some(good)).is_ok());
        // Une clé qui n'ouvre aucune donnée reste refusée.
        assert!(check_candidate(&[4u8; 32], &probes, || None).is_err());
        assert!(check_candidate(&[4u8; 32], &probes[..3], || None).is_err());
    }

    /// Données mélangées : une clé qui n'ouvre qu'un fichier étranger ne remplace pas la clé
    /// actuelle qui ouvre la majorité des données (sinon celles-ci deviendraient illisibles).
    #[test]
    fn mixed_data_keeps_the_better_current_key() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let probes = [seal(b"1", &b).unwrap(), seal(b"22", &a).unwrap(), seal(b"333", &a).unwrap()];
        assert!(check_candidate(&b, &probes, || Some(a)).is_err());
        // Clé actuelle absente (trousseau perdu) ou moins bonne : la candidate est acceptée.
        assert!(check_candidate(&b, &probes, || None).is_ok());
        assert!(check_candidate(&a, &probes, || Some(b)).is_ok());
    }

    use super::TEST_STATE as STATE;

    fn reset() {
        test_reset();
    }

    /// Trousseau utilisable ici ? (absent du conteneur de test sans session D-Bus).
    fn keychain_available() -> bool {
        entry().and_then(|e| match e.get_password() {
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(err.to_string()),
        })
        .is_ok()
    }

    #[test]
    fn required_encryption_never_writes_plaintext() {
        let _g = STATE.lock().unwrap_or_else(|p| p.into_inner());
        reset();
        // Exigé, aucune clé (trousseau absent, verrouillé ou vide) et création interdite : refus.
        set_required(true, false);
        let err = encode(b"{\"title\":\"secret\"}").unwrap_err();
        assert!(err.contains("rien n'est écrit en clair"), "{err}");
        assert!(!enabled());
        // Trousseau absent : même avec création autorisée, toujours un refus (jamais de clair).
        if !keychain_available() {
            set_required(true, true);
            assert!(encode(b"secret").is_err());
            assert!(!enabled());
        }
        // Clé de nouveau disponible : chiffré, et le chiffrement redevient actif.
        set_required(true, false);
        *KEY.lock().unwrap() = Some([9u8; 32]);
        *LAST_ERROR.lock().unwrap() = Some("trousseau verrouillé".into());
        let sealed = encode(b"secret").unwrap();
        assert!(is_sealed(&sealed));
        assert_eq!(open(&sealed, &[9u8; 32]).unwrap(), b"secret");
        assert!(enabled());
        assert!(LAST_ERROR.lock().unwrap().is_none());
        // Actif mais clé perdue en cours de route (cache vidé, trousseau absent) : erreur, pas de clair.
        if !keychain_available() {
            *KEY.lock().unwrap() = None;
            assert!(encode(b"secret").is_err());
        }
        // Désactivé explicitement par l'utilisateur : le clair redevient légitime.
        ENABLED.store(false, Ordering::SeqCst);
        set_required(false, false);
        assert_eq!(encode(b"x").unwrap(), b"x");
        // `may_create` n'a de sens que si le chiffrement est exigé.
        set_required(false, true);
        assert!(!MAY_CREATE.load(Ordering::SeqCst));
        reset();
    }

    /// N5 (b) : clé obtenue après le démarrage (trousseau déverrouillé plus tard) ; les fichiers
    /// restés en clair n'étaient rechiffrés qu'au lancement suivant. Un rechiffrement est demandé
    /// une seule fois, et jamais quand le chiffrement a été désactivé entre-temps.
    #[test]
    fn key_available_later_requests_one_reseal() {
        let _g = STATE.lock().unwrap_or_else(|p| p.into_inner());
        reset();
        set_required(true, false);
        // Clé toujours absente : écriture refusée, rien à rechiffrer.
        assert!(encode(b"secret").is_err());
        assert!(!take_reseal_pending());
        // Trousseau déverrouillé : l'écriture suivante est chiffrée et demande un rechiffrement.
        *KEY.lock().unwrap() = Some([9u8; 32]);
        assert!(is_sealed(&encode(b"secret").unwrap()));
        assert!(take_reseal_pending());
        assert!(!take_reseal_pending(), "demandé une seule fois");
        // Chiffrement déjà actif : aucune nouvelle demande.
        assert!(is_sealed(&encode(b"x").unwrap()));
        assert!(!take_reseal_pending());
        // Demande en attente puis chiffrement désactivé : abandonnée (sinon tout serait déchiffré).
        ENABLED.store(false, Ordering::SeqCst);
        encode(b"x").unwrap();
        ENABLED.store(false, Ordering::SeqCst);
        assert!(!take_reseal_pending());
        // Activation explicite (`reseal_all` suit) : la demande en attente est soldée.
        set_required(true, false);
        encode(b"x").unwrap();
        set_enabled(true).unwrap();
        assert!(!take_reseal_pending());
        // Chiffrement non exigé : écriture en clair, aucune demande.
        reset();
        assert_eq!(encode(b"x").unwrap(), b"x");
        assert!(!take_reseal_pending());
        reset();
    }

    /// Avec un trousseau (dbus-run-session + gnome-keyring) : bonne clé enregistrée, mauvaise
    /// clé refusée sans toucher au trousseau. Sans trousseau : la vérification par la sonde est
    /// passée et seule l'écriture dans le trousseau échoue.
    #[test]
    fn recovery_key_import_against_keychain() {
        let _g = STATE.lock().unwrap_or_else(|p| p.into_inner());
        reset();
        let good = [5u8; 32];
        let sealed = seal(b"{}", &good).unwrap();
        if !keychain_available() {
            let err = import_key(&encode_key(&good), std::slice::from_ref(&sealed)).unwrap_err();
            assert!(err.contains("Trousseau"), "{err}");
            assert!(KEY.lock().unwrap().is_none());
            reset();
            return;
        }
        import_key(&encode_key(&good), std::slice::from_ref(&sealed)).unwrap();
        *KEY.lock().unwrap() = None;
        assert_eq!(key(false).unwrap(), Some(good));
        // Mauvaise clé : refusée, le trousseau garde la bonne.
        assert!(import_key(&encode_key(&[6u8; 32]), std::slice::from_ref(&sealed)).is_err());
        *KEY.lock().unwrap() = None;
        assert_eq!(key(false).unwrap(), Some(good));
        // Aucune donnée chiffrée : n'importe quelle clé bien formée remplace l'ancienne.
        import_key(&encode_key(&[7u8; 32]), &[]).unwrap();
        *KEY.lock().unwrap() = None;
        assert_eq!(key(false).unwrap(), Some([7u8; 32]));
        entry().unwrap().delete_credential().unwrap();
        reset();
    }
}
