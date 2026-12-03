//! Outils web : recherche via SearXNG (auto-hébergeable) et lecture de pages.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

const MAX_PAGE_BYTES: usize = 3 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Résolveur DNS du client de `fetch_url` : l'adresse vérifiée est celle utilisée pour
/// la connexion. Sans lui, reqwest résoudrait le nom une seconde fois et un domaine à
/// TTL nul pourrait répondre « public » à `check_public` puis 127.0.0.1 à la connexion
/// (DNS rebinding).
struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(resolve_public(name.as_str().to_owned()))
    }
}

/// Résout `host` et refuse la réponse entière si l'une des adresses est privée ou locale.
/// Le port est ignoré : reqwest le remplace par celui de l'URL.
async fn resolve_public(host: String) -> Result<reqwest::dns::Addrs, BoxError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
    if addrs.is_empty() {
        return Err(format!("Résolution DNS impossible pour {host} : aucune adresse").into());
    }
    if addrs.iter().any(|a| is_private(a.ip())) {
        return Err(format!("Accès refusé : {host} pointe vers une adresse privée ou locale").into());
    }
    let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
    Ok(addrs)
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        // UA générique : on ne transmet rien d'identifiant aux sites visités.
        .user_agent("Mozilla/5.0 (compatible; VeniceDesktop)")
        .redirect(reqwest::redirect::Policy::none())
        // Pas de proxy (HTTP(S)_PROXY…) : c'est lui qui résoudrait le nom, hors de notre contrôle.
        .no_proxy()
        .dns_resolver(Arc::new(PublicResolver))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())
}

pub async fn searxng(instance: &str, query: &str) -> Result<String, String> {
    let instance = instance.trim().trim_end_matches('/');
    if instance.is_empty() {
        return Err("Aucune instance SearXNG configurée (Réglages → Outils).".into());
    }
    let resp = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?
        .get(format!("{instance}/search"))
        .query(&[("q", query), ("format", "json")])
        .send()
        .await
        .map_err(|e| format!("SearXNG injoignable : {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "SearXNG a répondu {} (le format JSON doit être activé : search.formats dans settings.yml)",
            resp.status()
        ));
    }
    let v: Value = resp.json().await.map_err(|e| format!("Réponse SearXNG invalide : {e}"))?;
    let mut out = String::new();
    for (i, r) in v["results"].as_array().into_iter().flatten().take(8).enumerate() {
        out.push_str(&format!(
            "[{}] {}\n{}\n{}\n\n",
            i + 1,
            r["title"].as_str().unwrap_or_default(),
            r["url"].as_str().unwrap_or_default(),
            r["content"].as_str().unwrap_or_default().trim()
        ));
    }
    if out.is_empty() {
        return Err("Aucun résultat".into());
    }
    Ok(out)
}

/// IPv4 contenue dans deux segments IPv6 consécutifs.
fn embedded_v4(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// Adresse non routable publiquement (ou qui peut mener au réseau local) : refusée.
fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast() // 224.0.0.0/4
                || v4.is_documentation()
                || o[0] == 0 // 0.0.0.0/8 (« ce réseau »)
                || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT 100.64.0.0/10
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 (IETF)
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 (bancs de test)
                || o[0] >= 240 // 240.0.0.0/4 réservé (inclut la diffusion)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast() // ff00::/8
                || (s[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (s[0] & 0xffc0) == 0xfe80 // lien local fe80::/10
                || (s[0] & 0xffc0) == 0xfec0 // site local fec0::/10 (obsolète)
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0]) // 100::/64 (rejet)
                || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 (documentation)
                // Teredo 2001::/32 : tunnel UDP vers une IPv4 choisie par l'adresse (obfusquée).
                || (s[0] == 0x2001 && s[1] == 0)
                || (s[0] == 0x2001 && s[1] == 2 && s[2] == 0) // 2001:2::/48 (bancs de test)
                // IPv4 traduite (SIIT) ::ffff:0:a.b.c.d : on juge l'IPv4 incluse.
                || (s[..6] == [0, 0, 0, 0, 0xffff, 0] && is_private(IpAddr::V4(embedded_v4(s[6], s[7]))))
                || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001) // NAT64 local 64:ff9b:1::/48
                // IPv4 mappée (::ffff:a.b.c.d) ou compatible (::a.b.c.d, obsolète) : on juge
                // l'IPv4 incluse (`::1` et `::` sont déjà refusés plus haut).
                || v6.to_ipv4_mapped().is_some_and(|v4| is_private(IpAddr::V4(v4)))
                || (s[..6] == [0; 6] && is_private(IpAddr::V4(embedded_v4(s[6], s[7]))))
                // NAT64 64:ff9b::/96 : la passerelle joint l'IPv4 incluse.
                || (s[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] && is_private(IpAddr::V4(embedded_v4(s[6], s[7]))))
                // 6to4 2002::/16 : l'IPv4 du relais est dans les segments 1 et 2.
                || (s[0] == 0x2002 && is_private(IpAddr::V4(embedded_v4(s[1], s[2]))))
        }
    }
}

/// Le modèle ne doit pas pouvoir sonder le réseau local (routeur, NAS, services internes…).
/// Vérifiée à chaque étape de redirection ; indispensable pour les IP littérales, que
/// reqwest ne fait pas passer par `PublicResolver`.
async fn check_public(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Seules les URL http(s) sont autorisées".into());
    }
    let host = url.host_str().ok_or("URL sans hôte")?;
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host.trim_matches(|c| c == '[' || c == ']'), port))
        .await
        .map_err(|e| format!("Résolution DNS impossible pour {host} : {e}"))?;
    for a in addrs {
        if is_private(a.ip()) {
            return Err(format!("Accès refusé : {host} pointe vers une adresse privée ou locale"));
        }
    }
    Ok(())
}

pub async fn fetch_url(url: &str, max_chars: usize) -> Result<String, String> {
    let client = client()?;
    let mut url = reqwest::Url::parse(url).map_err(|e| format!("URL invalide : {e}"))?;
    let mut resp = None;
    for _ in 0..=MAX_REDIRECTS {
        check_public(&url).await?;
        let r = client.get(url.clone()).send().await.map_err(|e| format!("Téléchargement impossible : {e}"))?;
        if r.status().is_redirection() {
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|l| l.to_str().ok())
                .ok_or("Redirection sans destination")?;
            url = url.join(loc).map_err(|e| e.to_string())?;
            continue;
        }
        resp = Some(r);
        break;
    }
    let resp = resp.ok_or("Trop de redirections")?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("{url} a répondu {status}"));
    }
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        body.extend_from_slice(&chunk);
        if body.len() > MAX_PAGE_BYTES {
            body.truncate(MAX_PAGE_BYTES);
            break;
        }
    }

    let text = if ctype.contains("html") || ctype.is_empty() && body.starts_with(b"<") {
        html2text::from_read(&body[..], 100).map_err(|e| e.to_string())?
    } else if ctype.starts_with("text/") || ctype.contains("json") || ctype.contains("xml") {
        String::from_utf8_lossy(&body).into_owned()
    } else {
        return Err(format!("Type de contenu non pris en charge : {ctype}"));
    };
    let text = collapse_blank_lines(&text);
    let total = text.chars().count();
    let mut out: String = text.chars().take(max_chars).collect();
    if total > max_chars {
        out.push_str(&format!("\n\n[… tronqué : {max_chars} caractères affichés sur {total}]"));
    }
    Ok(format!("URL : {url}\n\n{out}"))
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ranges_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "172.16.0.1", "169.254.1.1", "100.64.0.1", "::1", "fd00::1", "fe80::1", "::ffff:192.168.0.1"] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "51.15.0.1", "2a01:4f8::1"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn special_ipv4_ranges_are_blocked() {
        for ip in [
            "0.0.0.0",
            "0.1.2.3",         // 0.0.0.0/8
            "192.0.0.8",       // 192.0.0.0/24
            "192.0.2.1",       // documentation
            "198.18.0.1",      // 198.18.0.0/15
            "198.19.255.254",  // 198.18.0.0/15
            "224.0.0.1",       // multidiffusion
            "239.255.255.250", // SSDP
            "240.0.0.1",       // réservé
            "255.255.255.255", // diffusion
            "100.127.255.255", // CGNAT (borne haute)
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "198.20.0.1", "192.0.1.1", "223.255.255.255", "100.63.255.255"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn special_ipv6_ranges_are_blocked() {
        for ip in [
            "::",
            "::1",
            "::127.0.0.1",      // IPv4 compatible
            "::192.168.1.1",    // IPv4 compatible
            "::ffff:127.0.0.1", // IPv4 mappée
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::a9fe:a9fe", // NAT64 vers 169.254.169.254
            "64:ff9b:1::1",       // NAT64 local
            "fec0::1",            // site local
            "ff02::1",            // multidiffusion
            "ff05::2",
            "2002:c0a8:0101::1", // 6to4 vers 192.168.1.1
            "2001:db8::1",       // documentation
            "100::1",            // préfixe de rejet
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["64:ff9b::8.8.8.8", "::ffff:8.8.8.8", "2002:0808:0808::1", "2606:4700::1111"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn localhost_urls_are_refused() {
        let err = fetch_url("http://localhost:8080/admin", 1000).await.unwrap_err();
        assert!(err.contains("privée"), "{err}");
    }

    #[tokio::test]
    async fn resolver_refuses_private_names() {
        match resolve_public("localhost".into()).await {
            Ok(_) => panic!("localhost doit être refusé"),
            Err(err) => assert!(err.to_string().contains("privée"), "{err}"),
        }
    }

    // ---------------------------------------------------------------- serveurs locaux

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serveur HTTP local qui renvoie toujours `reply` ; compte les connexions et
    /// conserve l'en-tête de chaque requête reçue.
    async fn local_server(reply: String) -> (u16, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let (h, hd) = (hits.clone(), heads.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                h.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                hd.lock().unwrap().push(String::from_utf8_lossy(&buf).into_owned());
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (port, hits, heads)
    }

    const OK_PAGE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret";

    #[test]
    fn embedded_ipv4_forms_are_blocked() {
        for ip in [
            "::ffff:7f00:1",          // IPv4 mappée, forme hexadécimale
            "::ffff:169.254.169.254", // métadonnées cloud
            "::7f00:1",               // IPv4 compatible
            "64:ff9b::7f00:1",        // NAT64
            "2002:7f00:1::",          // 6to4 vers 127.0.0.1
            "2002:a9fe:a9fe::1",      // 6to4 vers 169.254.169.254
            "::ffff:0.0.0.0",
            "::ffff:100.64.0.1",      // CGNAT
            "::ffff:224.0.0.1",       // multidiffusion
            "fe80::1",
            "febf::1",                // fin de fe80::/10
            "fc00::1",
            "fdff:ffff::1",
            "ff0e::1",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Régression : Teredo (2001::/32) et l'IPv4 traduite (::ffff:0:0/96) n'étaient pas
    /// refusés. Une adresse Teredo désigne une IPv4 (obfusquée) jointe par tunnel UDP.
    #[test]
    fn teredo_and_translated_ipv4_are_blocked() {
        for ip in [
            "2001:0:4136:e378:8000:63bf:80ff:fffe", // Teredo, client 127.0.0.1 (obfusqué)
            "2001:0:7f00:1::1",                     // Teredo, serveur 127.0.0.1
            "2001::1",
            "2001:2::1",         // bancs de test 2001:2::/48
            "::ffff:0:7f00:1",   // IPv4 traduite (SIIT) vers 127.0.0.1
            "::ffff:0:a00:1",    // IPv4 traduite vers 10.0.0.1
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["2001:4860:4860::8888", "2001:1::1:0:0:1", "2001:3::1", "::ffff:0:808:808"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn obfuscated_private_urls_are_refused() {
        for url in [
            "http://127.0.0.1/",
            "http://2130706433/",    // décimal
            "http://0177.0.0.1/",    // octal
            "http://0x7f.1/",        // hexadécimal abrégé
            "http://0x7f000001/",
            "http://127.1/",
            "http://0.0.0.0/",
            "http://0/",
            "http://[::]/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:7f00:1]/",
            "http://[64:ff9b::7f00:1]/",
            "http://[2002:7f00:1::]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "http://[ff02::1]/",
            "http://example.com@127.0.0.1/", // userinfo : l'hôte réel est 127.0.0.1
            "http://user:pw@127.0.0.1:8080/",
            "https://127.0.0.1:443/",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://224.0.0.1/",
            "http://LOCALHOST/",
            "http://localhost./", // point final
        ] {
            let err = fetch_url(url, 1000).await.unwrap_err();
            assert!(err.contains("privée") || err.contains("Résolution DNS impossible"), "{url} : {err}");
        }
        // *.localhost : soit non résolu, soit résolu en local ; jamais téléchargé.
        assert!(fetch_url("http://foo.localhost/", 1000).await.is_err());
        assert!(fetch_url("http://foo.localhost./", 1000).await.is_err());
    }

    #[tokio::test]
    async fn real_local_server_is_never_contacted() {
        let (port, hits, _) = local_server(OK_PAGE.into()).await;
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://2130706433:{port}/"),
            format!("http://0x7f.1:{port}/"),
            format!("http://0177.0.0.1:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            format!("http://evil.example@127.0.0.1:{port}/"),
            format!("http://0.0.0.0:{port}/"),
        ] {
            assert!(fetch_url(&url, 1000).await.is_err(), "{url}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// Le client de `fetch_url` filtre à la connexion (résolveur) : même sans passer par
    /// `check_public`, un nom résolu en adresse locale n'est pas joint. C'est ce qui empêche
    /// le DNS rebinding (réponse publique à la vérification, privée à la connexion).
    #[tokio::test]
    async fn client_resolver_blocks_private_names_at_connect_time() {
        let (port, hits, _) = local_server(OK_PAGE.into()).await;
        let c = client().unwrap();
        let err = c.get(format!("http://localhost:{port}/")).send().await.unwrap_err();
        assert!(format!("{err:?}").contains("privée"), "{err:?}");
        assert!(c.get(format!("http://localhost.:{port}/")).send().await.is_err());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// Redirections : le client ne les suit pas lui-même et chaque destination est
    /// revérifiée (par `check_public` puis par le résolveur).
    #[tokio::test]
    async fn redirects_to_private_addresses_are_refused() {
        let (target, target_hits, _) = local_server(OK_PAGE.into()).await;
        for loc in [
            format!("http://127.0.0.1:{target}/"),
            format!("http://localhost:{target}/"),
            format!("http://[::ffff:7f00:1]:{target}/"),
            format!("http://2130706433:{target}/"),
            "file:///etc/passwd".to_string(),
        ] {
            let (first, _, _) =
                local_server(format!("HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
            // Premier saut joint par IP littérale : seul `check_public` l'aurait refusé.
            let start = reqwest::Url::parse(&format!("http://127.0.0.1:{first}/")).unwrap();
            let resp = client().unwrap().get(start.clone()).send().await.unwrap();
            assert_eq!(resp.status(), 302, "redirection suivie automatiquement");
            let next = start.join(resp.headers()[reqwest::header::LOCATION].to_str().unwrap()).unwrap();
            assert!(check_public(&next).await.is_err(), "{next}");
            if next.host_str() == Some("localhost") {
                assert!(client().unwrap().get(next).send().await.is_err());
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn non_http_schemes_are_refused() {
        for url in ["file:///etc/passwd", "ftp://ftp.example.com/x", "gopher://127.0.0.1:70/_x", "data:text/plain,hi", "javascript:alert(1)", "ws://example.com/"] {
            let err = fetch_url(url, 1000).await.unwrap_err();
            assert!(err.contains("http(s)") || err.contains("URL invalide"), "{url} : {err}");
        }
    }

    /// Aucun identifiant (clé d'API Venice, cookie…) n'est envoyé aux pages lues.
    #[tokio::test]
    async fn fetch_client_sends_no_credentials() {
        let (port, _, heads) = local_server(OK_PAGE.into()).await;
        // IP littérale : contourne le résolveur pour observer la requête envoyée.
        let resp = client().unwrap().get(format!("http://127.0.0.1:{port}/")).send().await.unwrap();
        assert_eq!(resp.text().await.unwrap(), "secret");
        let head = heads.lock().unwrap()[0].to_ascii_lowercase();
        assert!(!head.contains("authorization"), "{head}");
        assert!(!head.contains("cookie"), "{head}");
        assert!(!head.contains("venice-desktop/") && head.contains("user-agent: mozilla/5.0 (compatible; venicedesktop)"), "{head}");
    }
}
