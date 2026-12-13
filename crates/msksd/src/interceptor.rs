//! The secret interceptor (original: `interceptor/*`, a mitmproxy embedding;
//! here a small transparent HTTP/1.1 proxy on hyper + rustls).
//!
//! One listener per armed workspace on `tap_ip:interceptor_port`; nft
//! redirects the guest's tcp 80/443 to it (`msks-net`). A workspace is armed
//! while at least one live placeholder covers it. Per connection:
//! gate by name (egress consent), splice when no placeholder covers the
//! name, otherwise terminate TLS with a leaf from our CA and swap sentinels
//! in headers and query for the secret. Only HTTP/1.1 is spoken to the
//! guest (ALPN `http/1.1`); h2 and upgrades are deferred.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::Engine;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::http::request::Parts;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use msks_core::egress::{EgressPolicy, ports_for};
use msks_core::settings::NetSettings;
use msks_net::consent::{ConsentPort, Verdict};
use msks_net::manager::NetManager;
use msks_store::{Store, Viewer};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::events::EventHub;
use crate::secrets::{PROBE_HOST, SecretState};
use crate::tls;

pub const CA_CERT: &str = "interceptor-ca.crt";
pub const CA_KEY: &str = "interceptor-ca.key";

/// What the guest reads when its egress policy blocks a destination: what
/// happened and the command (run on the host) that allows it.
fn msg_denied(ws: &str, host: &str) -> String {
    format!(
        "msks: blocked: {host} is not allowed for this workspace; the request was not forwarded.\nTo allow it, run on the host:  msks egress allow {ws} {host}\n(all the blocked names: msks egress ls {ws} --decision denied)\n"
    )
}
const MSG_LOCKED: &str = "msks: locked: no operator session within the unlock window; unlock the secret store from a client; the request was not forwarded.\n";
const MSG_UNAVAILABLE: &str =
    "msks: the secret service is unavailable; the request was not forwarded.\n";
const MSG_UPSTREAM: &str = "msks: could not reach the destination.\n";

type Body = BoxBody<Bytes, hyper::Error>;

/// One placeholder as the proxy sees it for a given workspace.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub name: String,
    pub sentinel: String,
    pub backend_ref: String,
    pub owner: u32,
    pub dests: Vec<String>,
    /// Whether the placeholder covers this workspace; the others are kept
    /// only to announce sightings (`dests` is never consulted for them).
    pub covers: bool,
}

struct ArmedListener {
    ip: Ipv4Addr,
    handle: JoinHandle<()>,
}

struct Ca {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

pub struct Interceptor {
    store: Store,
    hub: Arc<EventHub>,
    consent: Arc<dyn ConsentPort>,
    net: Option<Arc<NetManager>>,
    secrets: Arc<SecretState>,
    settings: NetSettings,
    ca: Ca,
    leaves: Mutex<HashMap<String, Arc<rustls::ServerConfig>>>,
    entries: RwLock<HashMap<String, Arc<Vec<Entry>>>>,
    armed: tokio::sync::Mutex<HashMap<String, ArmedListener>>,
    kick: tokio::sync::Notify,
    upstream: RwLock<Arc<rustls::ClientConfig>>,
    http_deny: RwLock<Vec<(Option<String>, HttpRule)>>,
    http_allow: RwLock<Vec<(Option<String>, HttpRule)>>,
    http_headers: RwLock<Vec<HeaderInject>>,
    /// Raw deny/allow rules from the environment; the stored policy adds to them.
    env_rules: RwLock<(Vec<String>, Vec<String>)>,
    policy: crate::policy::PolicyBook,
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

fn load_ca(dir: &Path) -> anyhow::Result<Ca> {
    std::fs::create_dir_all(dir)?;
    let (cp, kp) = (dir.join(CA_CERT), dir.join(CA_KEY));
    if !cp.exists() || !kp.exists() {
        let (c, k, ..) = tls::generate_ca_cn("msks interceptor CA")?;
        tls::write(&cp, &c, 0o644)?;
        tls::write(&kp, &k, 0o600)?;
    }
    let key = rcgen::KeyPair::from_pem(&std::fs::read_to_string(&kp)?)?;
    // The signing handle is rebuilt from the stored key; verification chains
    // on subject and key, both unchanged.
    let cert = tls::ca_params_cn("msks interceptor CA").self_signed(&key)?;
    Ok(Ca { cert, key })
}

pub(crate) fn client_config(extra: &[CertificateDer<'static>]) -> Arc<rustls::ClientConfig> {
    client_config_alpn(extra, &[b"http/1.1"])
}

/// Upstream config of the MITM: offers h2 and falls back to HTTP/1.1.
fn mitm_client_config(extra: &[CertificateDer<'static>]) -> Arc<rustls::ClientConfig> {
    client_config_alpn(extra, &[b"h2", b"http/1.1"])
}

fn client_config_alpn(
    extra: &[CertificateDer<'static>],
    alpn: &[&[u8]],
) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    let bundle = std::env::var("SSL_CERT_FILE")
        .unwrap_or_else(|_| "/etc/ssl/certs/ca-certificates.crt".into());
    if let Ok(f) = std::fs::File::open(bundle) {
        let certs: Vec<_> = rustls_pemfile::certs(&mut io::BufReader::new(f))
            .filter_map(Result::ok)
            .collect();
        roots.add_parsable_certificates(certs);
    }
    for c in extra {
        let _ = roots.add(c.clone());
    }
    let mut c = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    c.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Arc::new(c)
}

fn pem_chain(pem: &str) -> Vec<CertificateDer<'static>> {
    rustls_pemfile::certs(&mut pem.as_bytes())
        .filter_map(Result::ok)
        .collect()
}

fn server_config(
    cert_pem: &str,
    key_pem: &str,
    h2: bool,
) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_pem.as_bytes())?
        .ok_or_else(|| anyhow::anyhow!("no private key"))?;
    let mut c = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(pem_chain(cert_pem), key)?;
    c.alpn_protocols = if h2 {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Ok(Arc::new(c))
}

// ---- pure helpers -------------------------------------------------------

/// The SNI host name in a TLS ClientHello record, if any.
pub fn parse_sni(b: &[u8]) -> Option<String> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if b.len() < n {
            return None;
        }
        let (h, t) = b.split_at(n);
        *b = t;
        Some(h)
    }
    fn u16_of(b: &mut &[u8]) -> Option<usize> {
        let x = take(b, 2)?;
        Some(u16::from_be_bytes([x[0], x[1]]) as usize)
    }
    let mut b = b;
    if take(&mut b, 1)? != [0x16] {
        return None;
    }
    take(&mut b, 2)?;
    let rec = u16_of(&mut b)?;
    let mut b = &b[..b.len().min(rec)];
    if take(&mut b, 1)? != [0x01] {
        return None;
    }
    take(&mut b, 3 + 2 + 32)?;
    let sid = take(&mut b, 1)?[0] as usize;
    take(&mut b, sid)?;
    let cs = u16_of(&mut b)?;
    take(&mut b, cs)?;
    let cm = take(&mut b, 1)?[0] as usize;
    take(&mut b, cm)?;
    let ext_len = u16_of(&mut b)?;
    let mut ext = take(&mut b, ext_len)?;
    while ext.len() >= 4 {
        let ty = u16_of(&mut ext)?;
        let len = u16_of(&mut ext)?;
        let mut body = take(&mut ext, len)?;
        if ty == 0 {
            let _list = u16_of(&mut body)?;
            while !body.is_empty() {
                let nt = take(&mut body, 1)?[0];
                let nl = u16_of(&mut body)?;
                let name = take(&mut body, nl)?;
                if nt == 0 {
                    return String::from_utf8(name.to_vec())
                        .ok()
                        .map(|s| s.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

/// Whether `host` is one a placeholder's `dests` names (exact, or a
/// `.suffix` entry covering its subdomains).
pub fn dest_covers(dests: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    dests.iter().any(|d| {
        let d = d.to_ascii_lowercase();
        let d = d
            .rsplit_once(':')
            .map_or(d.as_str(), |(h, _)| h)
            .to_string();
        match d.strip_prefix('.') {
            Some(sfx) => host == sfx || host.ends_with(&d),
            None => host == d,
        }
    })
}

/// `*` matches within one `sep`-delimited piece, `**` anything.
fn glob(pat: &str, text: &str, sep: char) -> bool {
    fn go(p: &[u8], t: &[u8], sep: u8) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some(b'*') if p.get(1) == Some(&b'*') => {
                (0..=t.len()).any(|i| go(&p[2..], &t[i..], sep))
            }
            Some(b'*') => {
                let mut i = 0;
                loop {
                    if go(&p[1..], &t[i..], sep) {
                        return true;
                    }
                    if i >= t.len() || t[i] == sep {
                        return false;
                    }
                    i += 1;
                }
            }
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..], sep),
        }
    }
    go(pat.as_bytes(), text.as_bytes(), sep as u8)
}

/// `<workspace id>@<rule>` scopes a rule to one workspace; a bare rule is
/// global. (`@` never appears in a host, so the split is unambiguous.)
/// One header the daemon sets on matching requests (`MSKSD_HTTP_HEADERS`).
#[derive(Clone, Debug)]
pub struct HeaderInject {
    ws: Option<String>,
    host: String,
    name: hyper::header::HeaderName,
    value: HeaderValue,
}

/// `[<ws>@]<host glob> <Name>: <value>`.
fn parse_inject(raw: &str) -> Option<HeaderInject> {
    let raw = raw.trim();
    // A leading `ws@` has no space or colon before the `@`.
    let (ws, rest) = match raw.split_once('@') {
        Some((w, r)) if !w.is_empty() && !w.contains([' ', ':']) => (Some(w.to_string()), r),
        _ => (None, raw),
    };
    let (host, header) = rest.trim().split_once(' ')?;
    let (name, value) = header.split_once(':')?;
    Some(HeaderInject {
        ws,
        host: host.to_ascii_lowercase(),
        name: hyper::header::HeaderName::from_bytes(name.trim().as_bytes()).ok()?,
        value: HeaderValue::from_str(value.trim()).ok()?,
    })
}

fn parse_injects(raw: &[String]) -> Vec<HeaderInject> {
    raw.iter().filter_map(|r| parse_inject(r)).collect()
}

fn parse_rules(raw: &[String]) -> Vec<(Option<String>, HttpRule)> {
    raw.iter().filter_map(|r| scoped_rule(r)).collect()
}

fn scoped_rule(raw: &str) -> Option<(Option<String>, HttpRule)> {
    let raw = raw.trim();
    if let Some((ws, rule)) = raw.split_once('@')
        && !ws.is_empty()
        && !ws.contains([' ', '/', '?'])
    {
        return Some((Some(ws.to_string()), HttpRule::parse(rule)?));
    }
    Some((None, HttpRule::parse(raw)?))
}

/// The rules' verdict on one request.
pub enum RuleVerdict {
    Deny(String),
    Allow(String),
    NoAllowMatch,
    Default,
}

impl RuleVerdict {
    pub fn allow(&self) -> bool {
        matches!(self, Self::Allow(_) | Self::Default)
    }
    pub fn reason(&self) -> String {
        match self {
            Self::Deny(r) => format!("http-deny: {r}"),
            Self::Allow(r) => format!("http-allow: {r}"),
            Self::NoAllowMatch => "http-allow: no rule matches".into(),
            Self::Default => "default".into(),
        }
    }
}

type Scoped = Vec<(Option<String>, HttpRule)>;

/// Deny rules win; if any allow rule talks about the host, one must match.
fn evaluate(
    deny: &Scoped,
    allow: &Scoped,
    ws: &str,
    m: &str,
    host: &str,
    path: &str,
    q: &str,
) -> RuleVerdict {
    let in_scope = |s: &Option<String>| s.as_deref().is_none_or(|w| w == ws);
    if let Some((_, r)) = deny
        .iter()
        .find(|(s, r)| in_scope(s) && r.matches(m, host, path, q))
    {
        return RuleVerdict::Deny(r.raw.clone());
    }
    let relevant: Vec<&HttpRule> = allow
        .iter()
        .filter(|(s, r)| in_scope(s) && r.covers_host(host))
        .map(|(_, r)| r)
        .collect();
    if relevant.is_empty() {
        return RuleVerdict::Default;
    }
    match relevant.iter().find(|r| r.matches(m, host, path, q)) {
        Some(r) => RuleVerdict::Allow(r.raw.clone()),
        None => RuleVerdict::NoAllowMatch,
    }
}

/// One sbx-style HTTP deny rule: `[METHOD ]host[/path][?query]`.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpRule {
    raw: String,
    method: Option<String>,
    host: String,
    path: Option<String>,
    query: Option<String>,
}

impl HttpRule {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (method, rest) = match raw.split_once(' ') {
            Some((m, r)) if m.chars().all(|c| c.is_ascii_uppercase()) => {
                (Some(m.to_string()), r.trim())
            }
            _ => (None, raw),
        };
        let (rest, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q.to_string())),
            None => (rest, None),
        };
        let (host, path) = match rest.split_once('/') {
            Some((h, p)) => (h, Some(format!("/{p}"))),
            None => (rest, None),
        };
        (!host.is_empty()).then(|| Self {
            raw: raw.to_string(),
            method,
            host: host.to_ascii_lowercase(),
            path,
            query,
        })
    }

    /// Whether the rule talks about this host at all.
    pub fn covers_host(&self, host: &str) -> bool {
        glob(&self.host, &host.to_ascii_lowercase(), '.')
    }

    pub fn matches(&self, method: &str, host: &str, path: &str, query: &str) -> bool {
        self.method.as_deref().is_none_or(|m| m == method)
            && glob(&self.host, &host.to_ascii_lowercase(), '.')
            && self.path.as_deref().is_none_or(|p| glob(p, path, '/'))
            && self.query.as_deref().is_none_or(|q| query.contains(q))
    }
}

fn port_in(ports: &Option<Vec<u16>>, port: u16) -> bool {
    ports.as_ref().is_none_or(|p| p.contains(&port))
}

/// The allow list's verdict for a destination named `host` on `port`.
pub fn allowlisted(pol: &EgressPolicy, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return pol
            .ip_specs()
            .iter()
            .any(|s| s.matches(ip) && s.port.is_none_or(|p| p == port));
    }
    port_in(&ports_for(&host, &pol.host_specs()), port)
}

fn replace_bytes(hay: &[u8], needle: &[u8], rep: &[u8]) -> Option<Vec<u8>> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut out = Vec::with_capacity(hay.len());
    let (mut i, mut hit) = (0, false);
    while i < hay.len() {
        if hay[i..].starts_with(needle) {
            out.extend_from_slice(rep);
            i += needle.len();
            hit = true;
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    hit.then_some(out)
}

fn text(status: u16, body: &str) -> Response<Body> {
    let mut r = Response::new(
        Full::new(Bytes::from(body.to_string()))
            .map_err(|never| match never {})
            .boxed(),
    );
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    r.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

/// `SO_ORIGINAL_DST`: where the guest meant to connect before nft redirected.
fn original_dst(s: &TcpStream) -> io::Result<SocketAddrV4> {
    // SAFETY: zeroed sockaddr_in is a valid value; the length is passed.
    let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: fd is live and the out-pointers match `len`.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_IP,
            80, // SO_ORIGINAL_DST
            (&mut a as *mut libc::sockaddr_in).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SocketAddrV4::new(
        Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)),
        u16::from_be(a.sin_port),
    ))
}

/// Peek until the whole first TLS record is readable (or the first bytes of
/// a plain request are), without consuming anything.
async fn peek_hello(tcp: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    for _ in 0..1000 {
        let n = tcp.peek(buf).await?;
        if n == 0 || buf[0] != 0x16 {
            return Ok(n);
        }
        if n >= 5 {
            let need = 5 + u16::from_be_bytes([buf[3], buf[4]]) as usize;
            if n >= need.min(buf.len()) {
                return Ok(n);
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "no client hello"))
}

// ---- per-connection state -----------------------------------------------

struct Ctx {
    ws: String,
    /// TLS server name; `None` for plain HTTP.
    sni: Option<String>,
    dst: SocketAddrV4,
    denied: bool,
}

#[derive(Default)]
struct Conn {
    verdicts: Mutex<HashMap<(String, u16), bool>>,
    up: tokio::sync::Mutex<Option<(String, Up)>>,
}

/// The upstream connection: HTTP/1.1 (one request at a time) or HTTP/2.
enum Up {
    H1(hyper::client::conn::http1::SendRequest<Body>),
    H2(hyper::client::conn::http2::SendRequest<Body>),
}

impl Up {
    fn is_closed(&self) -> bool {
        match self {
            Up::H1(s) => s.is_closed(),
            Up::H2(s) => s.is_closed(),
        }
    }
}

/// Headers that belong to one HTTP/1.1 hop; HTTP/2 forbids them.
const HOP: [&str; 5] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
];

fn strip_hop(h: &mut hyper::HeaderMap) {
    for n in HOP {
        h.remove(n);
    }
}

impl Interceptor {
    pub fn new(
        store: Store,
        hub: Arc<EventHub>,
        consent: Arc<dyn ConsentPort>,
        net: Option<Arc<NetManager>>,
        secrets: Arc<SecretState>,
        settings: NetSettings,
        state_dir: &Path,
    ) -> anyhow::Result<Arc<Self>> {
        let me = Arc::new(Self {
            store,
            hub,
            consent,
            net,
            secrets,
            ca: load_ca(state_dir)?,
            leaves: Default::default(),
            entries: Default::default(),
            armed: Default::default(),
            kick: Default::default(),
            upstream: RwLock::new(mitm_client_config(&[])),
            http_deny: RwLock::new(Vec::new()),
            http_allow: RwLock::new(Vec::new()),
            env_rules: RwLock::new((settings.http_deny.clone(), settings.http_allow.clone())),
            policy: crate::policy::PolicyBook::load(state_dir),
            http_headers: RwLock::new(parse_injects(&settings.http_headers)),
            settings,
        });
        me.apply_rules();
        Ok(me)
    }

    /// Whether any HTTP rule applies to this workspace and host (an empty
    /// host asks about the workspace alone): those requests must be opened
    /// up, since the rules act on decrypted requests.
    fn rules_cover(&self, ws: &str, host: &str) -> bool {
        let in_scope = |s: &Option<String>| s.as_deref().is_none_or(|w| w == ws);
        let host = host.to_ascii_lowercase();
        let rule_hit = |l: &Vec<(Option<String>, HttpRule)>| {
            l.iter()
                .any(|(s, r)| in_scope(s) && (host.is_empty() || r.covers_host(&host)))
        };
        rule_hit(&self.http_deny.read().unwrap())
            || rule_hit(&self.http_allow.read().unwrap())
            || self
                .http_headers
                .read()
                .unwrap()
                .iter()
                .any(|i| in_scope(&i.ws) && (host.is_empty() || glob(&i.host, &host, '.')))
    }

    /// Replace the HTTP deny/allow rules (SIGHUP reload); in-flight requests
    /// finish under the rules they started with.
    pub fn set_http_rules(&self, deny: &[String], allow: &[String], headers: &[String]) {
        *self.http_headers.write().unwrap() = parse_injects(headers);
        *self.env_rules.write().unwrap() = (deny.to_vec(), allow.to_vec());
        self.apply_rules();
    }

    /// Rebuild the live rule lists: environment rules plus the stored policy.
    pub(crate) fn apply_rules(&self) {
        let (denv, aenv) = self.env_rules.read().unwrap().clone();
        let join = |mut a: Vec<String>, b: Vec<String>| {
            a.extend(b);
            parse_rules(&a)
        };
        *self.http_deny.write().unwrap() = join(denv, self.policy.raw("deny"));
        *self.http_allow.write().unwrap() = join(aenv, self.policy.raw("allow"));
        // A workspace may now need (or no longer need) its listener.
        self.kick();
    }

    pub fn policy(&self) -> &crate::policy::PolicyBook {
        &self.policy
    }

    /// What the HTTP rules say about a request, as the proxy would decide it.
    pub fn check(&self, ws: &str, m: &str, host: &str, path: &str, q: &str) -> (bool, String) {
        let v = evaluate(
            &self.http_deny.read().unwrap(),
            &self.http_allow.read().unwrap(),
            ws,
            m,
            host,
            path,
            q,
        );
        (v.allow(), v.reason())
    }

    /// The CA certificate the guest must trust (PEM). Tests only: the seed
    /// reads the CA from disk.
    #[cfg(test)]
    pub fn ca_pem(&self) -> String {
        self.ca.cert.pem()
    }

    /// Ask the reconcile loop to re-evaluate now (a placeholder changed).
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub fn spawn(self: &Arc<Self>) {
        if self.net.is_none() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            me.start_probe().await;
            loop {
                me.reconcile().await;
                tokio::select! {
                    _ = me.kick.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        });
    }

    fn leaf_config(&self, host: &str) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        if let Some(c) = self.leaves.lock().unwrap().get(host) {
            return Ok(c.clone());
        }
        let (c, k) = tls::generate_leaf(&self.ca.cert, &self.ca.key, host)?;
        let cfg = server_config(&c, &k, true)?;
        let mut g = self.leaves.lock().unwrap();
        if g.len() > 512 {
            g.clear();
        }
        g.insert(host.to_string(), cfg.clone());
        Ok(cfg)
    }

    // ---- arming ---------------------------------------------------------

    fn entries_of(&self, ws: &str) -> Arc<Vec<Entry>> {
        self.entries
            .read()
            .unwrap()
            .get(ws)
            .cloned()
            .unwrap_or_default()
    }

    async fn reconcile(self: &Arc<Self>) {
        let Some(net) = self.net.clone() else { return };
        let store = self.store.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            Ok::<_, msks_store::StoreError>((
                store.list_placeholders(Viewer::Daemon)?,
                store.list_workspaces(Viewer::Daemon)?,
            ))
        })
        .await;
        let Ok(Ok((rows, workspaces))) = loaded else {
            return;
        };
        let attached = net.attached();
        let port = self.settings.interceptor_port;
        let mut live = std::collections::HashSet::new();
        for (ws, att, current) in attached {
            let Some(w) = workspaces.iter().find(|w| w.id == ws) else {
                continue;
            };
            let mut list = Vec::new();
            for r in &rows {
                let owner = r["owner_uid"].as_u64().unwrap_or(0) as u32;
                let wss: Vec<String> = r["workspaces"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let covers = owner == w.owner_uid
                    && if wss.is_empty() {
                        w.secret_coverage != "scoped"
                    } else {
                        wss.contains(&ws)
                    };
                list.push(Entry {
                    id: r["id"].as_i64().unwrap_or(0),
                    name: r["name"].as_str().unwrap_or("").into(),
                    sentinel: r["sentinel"].as_str().unwrap_or("").into(),
                    backend_ref: r["backend_ref"].as_str().unwrap_or("").into(),
                    owner,
                    dests: if covers {
                        r["dests"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    },
                    covers,
                });
            }
            let armed = list.iter().any(|e| e.covers) || self.rules_cover(&ws, "");
            self.entries
                .write()
                .unwrap()
                .insert(ws.clone(), Arc::new(list));
            let mut a = self.armed.lock().await;
            if armed {
                live.insert(ws.clone());
                let stale = a
                    .get(&ws)
                    .is_none_or(|l| l.ip != att.tap_ip || l.handle.is_finished());
                if stale {
                    if let Some(old) = a.remove(&ws) {
                        old.handle.abort();
                    }
                    match TcpListener::bind((att.tap_ip, port)).await {
                        Ok(l) => {
                            let me = self.clone();
                            let w2 = ws.clone();
                            let handle = tokio::spawn(async move {
                                loop {
                                    let Ok((s, _)) = l.accept().await else {
                                        break;
                                    };
                                    let (me, ws) = (me.clone(), w2.clone());
                                    tokio::spawn(async move {
                                        if let Ok(dst) = original_dst(&s) {
                                            me.serve_conn(ws, s, dst).await;
                                        }
                                    });
                                }
                            });
                            a.insert(
                                ws.clone(),
                                ArmedListener {
                                    ip: att.tap_ip,
                                    handle,
                                },
                            );
                        }
                        Err(e) => {
                            tracing::warn!("interceptor bind {}:{port}: {e}", att.tap_ip);
                            continue;
                        }
                    }
                }
                if current != Some(port)
                    && let Err(e) = net.apply_interception(&ws, Some(port)).await
                {
                    tracing::warn!("arming {ws}: {e}");
                }
            } else {
                if current.is_some()
                    && let Err(e) = net.apply_interception(&ws, None).await
                {
                    tracing::warn!("disarming {ws}: {e}");
                }
                if let Some(old) = a.remove(&ws) {
                    old.handle.abort();
                }
            }
        }
        let mut a = self.armed.lock().await;
        a.retain(|ws, l| {
            let keep = live.contains(ws);
            if !keep {
                l.handle.abort();
            }
            keep
        });
        self.entries
            .write()
            .unwrap()
            .retain(|ws, _| live.contains(ws));
    }

    // ---- the probe service ------------------------------------------------

    /// `secretprobe.msks`: a basic-auth HTTPS endpoint answering `ok`, run on
    /// the host loopback. Its CA is private to this process and trusted only
    /// by the proxy's upstream side.
    async fn start_probe(self: &Arc<Self>) {
        let Ok((ca_pem, _, ca, key)) = tls::generate_ca_cn("msks probe CA") else {
            return;
        };
        let Ok((c, k)) = tls::generate_leaf(&ca, &key, PROBE_HOST) else {
            return;
        };
        let Ok(cfg) = server_config(&c, &k, false) else {
            return;
        };
        *self.upstream.write().unwrap() = mitm_client_config(&pem_chain(&ca_pem));
        let l = match TcpListener::bind((Ipv4Addr::LOCALHOST, self.settings.probe_port)).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("probe bind: {e}");
                return;
            }
        };
        let acceptor = TlsAcceptor::from(cfg);
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = l.accept().await else { break };
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(t) = acc.accept(s).await else { return };
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        // `POST /body`: the credential must arrive in the body (not a header);
                        // the answer echoes the body, so a guest can check what the proxy
                        // swapped on the way in and scrubbed on the way back.
                        if req.method() == hyper::Method::POST && req.uri().path() == "/body" {
                            let b = req.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
                            let real = base64::engine::general_purpose::STANDARD.encode(b"msks:msks");
                            return Ok::<_, Infallible>(if String::from_utf8_lossy(&b).contains(&real) {
                                text(200, &format!("got:{}", String::from_utf8_lossy(&b)))
                            } else {
                                text(401, "unauthorized")
                            });
                        }
                        let want = format!(
                            "Basic {}",
                            base64::engine::general_purpose::STANDARD.encode(b"msks:msks")
                        );
                        let ok = req
                            .headers()
                            .get(hyper::header::AUTHORIZATION)
                            .is_some_and(|v| v.as_bytes() == want.as_bytes());
                        Ok(if ok {
                            text(200, "ok")
                        } else {
                            let mut r = text(401, "unauthorized");
                            r.headers_mut().insert(
                                hyper::header::WWW_AUTHENTICATE,
                                HeaderValue::from_static("Basic realm=\"msks probe\""),
                            );
                            r
                        })
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(t), svc)
                        .await;
                });
            }
        });
    }

    // ---- the gate -----------------------------------------------------------

    /// Egress consent for a destination named `host` on `port`.
    pub async fn gate(&self, ws: &str, host: &str, port: u16) -> bool {
        let pol = self.consent.policy(ws);
        // The daemon's own probe is never an outside destination.
        if !pol.gated() || host == PROBE_HOST {
            return true;
        }
        let rem = self.consent.remembered(ws, Some(host), port);
        if matches!(rem, Some(Verdict::Deny { .. })) {
            return false;
        }
        if allowlisted(&pol, host, port) || matches!(rem, Some(Verdict::Allow { .. })) {
            return true;
        }
        if !pol.interactive() {
            return false;
        }
        matches!(
            self.consent.hold(ws, host, port).await,
            Verdict::Allow { .. }
        )
    }

    // ---- connections ----------------------------------------------------------

    /// Serve one redirected guest connection whose original destination is `dst`.
    pub async fn serve_conn(self: Arc<Self>, ws: String, tcp: TcpStream, dst: SocketAddrV4) {
        let r =
            tokio::time::timeout(Duration::from_secs(3600), self.conn_inner(ws, tcp, dst)).await;
        if let Ok(Err(e)) = r {
            tracing::debug!("interceptor connection: {e}");
        }
    }

    /// Open the upstream leg: the original destination address, or the name
    /// through the upstream proxy when one is installed (the proxy resolves).
    async fn dial(&self, host: &str, dst: SocketAddrV4) -> io::Result<TcpStream> {
        if host != PROBE_HOST && crate::upstream::is_set() {
            let target = if host.is_empty() {
                dst.ip().to_string()
            } else {
                host.to_string()
            };
            return crate::upstream::connect(&target, dst.port()).await;
        }
        TcpStream::connect(self.upstream_addr(host, dst)).await
    }

    fn upstream_addr(&self, host: &str, dst: SocketAddrV4) -> SocketAddr {
        if host == PROBE_HOST {
            (Ipv4Addr::LOCALHOST, self.settings.probe_port).into()
        } else {
            dst.into()
        }
    }

    async fn conn_inner(
        self: Arc<Self>,
        ws: String,
        tcp: TcpStream,
        dst: SocketAddrV4,
    ) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        let n = tokio::time::timeout(Duration::from_secs(10), peek_hello(&tcp, &mut buf))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hello"))??;
        if n == 0 {
            return Ok(());
        }
        if buf[0] != 0x16 {
            let ctx = Ctx {
                ws,
                sni: None,
                dst,
                denied: false,
            };
            return self.serve_http(tcp, ctx, false).await;
        }
        let sni = parse_sni(&buf[..n]);
        let host = sni.clone().unwrap_or_else(|| dst.ip().to_string());
        let allowed = self.gate(&ws, &host, dst.port()).await;
        if !allowed && sni.is_none() {
            return Ok(());
        }
        // MITM when a placeholder covers the name or an HTTP rule (deny,
        // allow, header injection) names it; otherwise splice untouched.
        let covered = allowed
            && (self
                .entries_of(&ws)
                .iter()
                .any(|e| e.covers && dest_covers(&e.dests, &host))
                || self.rules_cover(&ws, &host));
        if allowed && !covered {
            let mut up = self.dial(&host, dst).await?;
            let mut tcp = tcp;
            tokio::io::copy_bidirectional(&mut tcp, &mut up).await?;
            return Ok(());
        }
        // Denied: terminate TLS anyway so the guest reads a 403, not a reset.
        let cfg = self
            .leaf_config(&host)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let tls = TlsAcceptor::from(cfg).accept(tcp).await?;
        let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
        let ctx = Ctx {
            ws,
            sni,
            dst,
            denied: !allowed,
        };
        self.serve_http(tls, ctx, h2).await
    }

    async fn serve_http<S>(self: Arc<Self>, io: S, ctx: Ctx, h2: bool) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let ctx = Arc::new(ctx);
        let conn = Arc::new(Conn::default());
        let me = self.clone();
        let svc = service_fn(move |req| {
            let (me, ctx, conn) = (me.clone(), ctx.clone(), conn.clone());
            async move { Ok::<_, Infallible>(me.request(&ctx, &conn, req).await) }
        });
        if h2 {
            return hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(TokioIo::new(io), svc)
                .await
                .map_err(io::Error::other);
        }
        hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), svc)
            .with_upgrades()
            .await
            .map_err(io::Error::other)
    }

    async fn request(&self, ctx: &Ctx, conn: &Conn, mut req: Request<Incoming>) -> Response<Body> {
        let down_h2 = req.version() == hyper::Version::HTTP_2;
        let wants_upgrade = req.headers().contains_key(hyper::header::UPGRADE)
            && req.version() == hyper::Version::HTTP_11;
        let client_up = wants_upgrade.then(|| hyper::upgrade::on(&mut req));
        let (mut parts, body) = req.into_parts();
        let host = ctx.sni.clone().unwrap_or_else(|| {
            parts
                .headers
                .get(hyper::header::HOST)
                .and_then(|h| h.to_str().ok())
                .map(|h| {
                    h.rsplit_once(':')
                        .map_or(h, |(a, _)| a)
                        .to_ascii_lowercase()
                })
                .unwrap_or_else(|| ctx.dst.ip().to_string())
        });
        let port = ctx.dst.port();
        let allowed = if ctx.denied {
            false
        } else {
            let known = conn
                .verdicts
                .lock()
                .unwrap()
                .get(&(host.clone(), port))
                .copied();
            match known {
                Some(v) => v,
                None => {
                    let v = self.gate(&ctx.ws, &host, port).await;
                    conn.verdicts
                        .lock()
                        .unwrap()
                        .insert((host.clone(), port), v);
                    v
                }
            }
        };
        let decision = |verdict: &str, rule: &str| {
            tracing::info!(
                target: "msksd::decision",
                ws = %ctx.ws, host = %host, port, method = %parts.method,
                path = %parts.uri.path(), verdict, rule,
                "http decision"
            );
            self.policy.record(crate::policy::Decision {
                ts: crate::policy::now(),
                workspace: ctx.ws.to_string(),
                host: host.to_string(),
                port,
                method: parts.method.to_string(),
                path: parts.uri.path().to_string(),
                verdict: verdict.to_string(),
                rule: rule.to_string(),
            });
        };
        if !allowed {
            decision("deny", "egress-policy");
            return text(403, &msg_denied(&ctx.ws, &host));
        }
        let (m, pth, q) = (
            parts.method.as_str(),
            parts.uri.path(),
            parts.uri.query().unwrap_or(""),
        );
        // The guards drop before any await below.
        let blocked: Option<Response<Body>> = {
            let v = evaluate(
                &self.http_deny.read().unwrap(),
                &self.http_allow.read().unwrap(),
                &ctx.ws,
                m,
                &host,
                pth,
                q,
            );
            decision(if v.allow() { "allow" } else { "deny" }, &v.reason());
            match &v {
                RuleVerdict::Deny(raw) => Some(text(
                    403,
                    &format!(
                        "msks: blocked by HTTP rule `{raw}`; the request was not forwarded.\n"
                    ),
                )),
                RuleVerdict::NoAllowMatch => Some(text(
                    403,
                    "msks: blocked, no HTTP allow rule matches this request; the request was not forwarded.\n",
                )),
                _ => None,
            }
        };
        if let Some(r) = blocked {
            return r;
        }
        // Daemon-side credentials: set after the policy verdict, so a denied
        // request never carries them.
        for inj in self.http_headers.read().unwrap().iter() {
            if inj.ws.as_deref().is_none_or(|w| w == ctx.ws)
                && glob(&inj.host, &host.to_ascii_lowercase(), '.')
            {
                parts.headers.insert(inj.name.clone(), inj.value.clone());
            }
        }
        let entries = self.entries_of(&ctx.ws);
        let req_path = parts.uri.path().to_string();
        let head = self.swap(ctx, &host, &entries, &mut parts).await;
        let (body, in_body) = match self
            .swap_body(ctx, &host, &entries, &mut parts, body)
            .await
        {
            Ok(b) => b,
            Err(r) => return r,
        };
        let swapped = matches!(&head, Ok(h) if *h || in_body);
        if swapped {
            // So the answer arrives readable and can be scrubbed of the secret.
            parts.headers.remove(hyper::header::ACCEPT_ENCODING);
        }
        match head.map(|h| h || in_body) {
            Ok(true) if ctx.sni.is_some() => {
                // The destination is the one the wire named, never a
                // Host header the guest chose.
                let auth = if port == 443 {
                    host.clone()
                } else {
                    format!("{host}:{port}")
                };
                if let Ok(v) = HeaderValue::from_str(&auth) {
                    parts.headers.insert(hyper::header::HOST, v);
                }
            }
            Ok(_) => {}
            Err(r) => return r,
        }
        let req = Request::from_parts(parts, body);
        match self.forward(ctx, conn, &host, req).await {
            Ok(mut r) => {
                if r.status() == StatusCode::SWITCHING_PROTOCOLS {
                    // A WebSocket (or other) upgrade: splice both sides,
                    // and never reuse this upstream connection.
                    *conn.up.lock().await = None;
                    if let Some(c) = client_up {
                        let s = hyper::upgrade::on(&mut r);
                        tokio::spawn(async move {
                            if let (Ok(a), Ok(b)) = (c.await, s.await) {
                                let (mut a, mut b) = (TokioIo::new(a), TokioIo::new(b));
                                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                            }
                        });
                    }
                }
                if down_h2 {
                    strip_hop(r.headers_mut());
                }
                if swapped {
                    self.scrub_response(ctx, &host, &req_path, &entries, r).await
                } else {
                    r.map(|b| b.boxed())
                }
            }
            Err(e) => {
                tracing::debug!("interceptor upstream {host}: {e}");
                text(502, MSG_UPSTREAM)
            }
        }
    }

    // ---- the swap -------------------------------------------------------------

    fn announce(&self, event: &str, ws: &str, e: &Entry, host: &str) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        self.hub.publish(
            event,
            json!({"placeholder_id": e.id, "workspace_id": ws, "name": e.name, "host": host, "ts": ts}),
            Some(e.owner),
        );
    }

    async fn valid(&self, sentinel: &str) -> Result<bool, ()> {
        let (store, s) = (self.store.clone(), sentinel.to_string());
        match tokio::task::spawn_blocking(move || store.placeholder_valid(&s)).await {
            Ok(Ok(v)) => Ok(v),
            _ => Err(()),
        }
    }

    /// Replace sentinels in headers and query. `Ok(true)` when something was
    /// swapped; `Err` is the refusal to send back.
    async fn swap(
        &self,
        ctx: &Ctx,
        host: &str,
        entries: &[Entry],
        parts: &mut Parts,
    ) -> Result<bool, Response<Body>> {
        let query = parts.uri.query().unwrap_or("").to_string();
        let mut swapped = false;
        for e in entries {
            let needle = e.sentinel.as_bytes();
            let present = parts.headers.iter().any(|(k, v)| {
                contains(k.as_str().as_bytes(), needle) || contains(v.as_bytes(), needle)
            }) || contains(query.as_bytes(), needle);
            if !present {
                continue;
            }
            if !e.covers || !dest_covers(&e.dests, host) {
                self.announce("secret.sighting", &ctx.ws, e, host);
                continue;
            }
            match self.valid(&e.sentinel).await {
                Err(()) => return Err(text(502, MSG_UNAVAILABLE)),
                Ok(false) => continue,
                Ok(true) => {}
            }
            let Some(secret) = self.secrets.plain.read(&e.backend_ref) else {
                return Err(text(423, MSG_LOCKED));
            };
            let rep = secret.as_bytes();
            let mut new = hyper::HeaderMap::new();
            for (k, v) in parts.headers.iter() {
                let k2 = replace_bytes(k.as_str().as_bytes(), needle, rep)
                    .and_then(|b| HeaderName::from_bytes(&b).ok())
                    .unwrap_or_else(|| k.clone());
                let v2 = replace_bytes(v.as_bytes(), needle, rep)
                    .and_then(|b| HeaderValue::from_bytes(&b).ok())
                    .unwrap_or_else(|| v.clone());
                new.append(k2, v2);
            }
            parts.headers = new;
            if let Some(q) = replace_bytes(query.as_bytes(), needle, rep)
                && let Ok(q) = String::from_utf8(q)
            {
                let pq = format!("{}?{q}", parts.uri.path());
                let mut up = parts.uri.clone().into_parts();
                up.path_and_query = pq.parse().ok();
                if let Ok(u) = hyper::Uri::from_parts(up) {
                    parts.uri = u;
                }
            }
            swapped = true;
            self.announce("secret.swap", &ctx.ws, e, host);
        }
        Ok(swapped)
    }

    /// Replace sentinels in a small text body (JSON, form, text). Skipped
    /// for compressed, binary or unsized bodies and when no secret covers
    /// the destination: those stream through untouched.
    async fn swap_body(
        &self,
        ctx: &Ctx,
        host: &str,
        entries: &[Entry],
        parts: &mut Parts,
        body: Incoming,
    ) -> Result<(Body, bool), Response<Body>> {
        let cands: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.covers && dest_covers(&e.dests, host))
            .collect();
        if cands.is_empty() {
            return Ok((body.boxed(), false));
        }
        let Some((len, kind)) = body_swappable(&parts.headers) else {
            // Chunked or large text: replaced as it streams by.
            let Some(kind) = body_kind(&parts.headers) else {
                return Ok((body.boxed(), false));
            };
            let mut pairs = Vec::new();
            for e in cands {
                match self.valid(&e.sentinel).await {
                    Err(()) => return Err(text(502, MSG_UNAVAILABLE)),
                    Ok(false) => continue,
                    Ok(true) => {}
                }
                let Some(secret) = self.secrets.plain.read(&e.backend_ref) else {
                    continue;
                };
                pairs.push((
                    e.sentinel.clone().into_bytes(),
                    encode_secret(kind, &secret).into_bytes(),
                ));
                self.announce("secret.swap", &ctx.ws, e, host);
            }
            if pairs.is_empty() {
                return Ok((body.boxed(), false));
            }
            parts.headers.remove(hyper::header::CONTENT_LENGTH);
            return Ok((crate::swapstream::ReplaceBody::new(body.boxed(), pairs).boxed(), true));
        };
        let Ok(collected) = body.collect().await else {
            return Err(text(400, "msks: could not read the request body.\n"));
        };
        let mut data = collected.to_bytes().to_vec();
        debug_assert!(data.len() <= len);
        let mut swapped = false;
        for e in cands {
            let needle = e.sentinel.as_bytes();
            if !contains(&data, needle) {
                continue;
            }
            match self.valid(&e.sentinel).await {
                Err(()) => return Err(text(502, MSG_UNAVAILABLE)),
                Ok(false) => continue,
                Ok(true) => {}
            }
            let Some(secret) = self.secrets.plain.read(&e.backend_ref) else {
                return Err(text(423, MSG_LOCKED));
            };
            let rep = encode_secret(kind, &secret);
            if let Some(n) = replace_bytes(&data, needle, rep.as_bytes()) {
                data = n;
                swapped = true;
                self.announce("secret.swap", &ctx.ws, e, host);
            }
        }
        if swapped && let Ok(v) = HeaderValue::from_str(&data.len().to_string()) {
            parts.headers.insert(hyper::header::CONTENT_LENGTH, v);
        }
        let b = Full::new(Bytes::from(data))
            .map_err(|e| match e {})
            .boxed();
        Ok((b, swapped))
    }

    /// The reverse swap: an answer to a request that carried a secret gets
    /// that secret turned back into its placeholder, so an API that echoes it
    /// never shows it to the guest. Small JSON answers are read whole; a
    /// credential they hand out (an OAuth refresh, a created key) is stored
    /// as a placeholder of its own and the answer carries that
    /// (`rotate.rs`). Event streams and other text are replaced as they
    /// stream by. Compressed or binary answers pass untouched.
    async fn scrub_response(
        &self,
        ctx: &Ctx,
        host: &str,
        path: &str,
        entries: &[Entry],
        r: Response<Incoming>,
    ) -> Response<Body> {
        let Some(kind) = body_kind(r.headers()) else {
            return r.map(|b| b.boxed());
        };
        let cands: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.covers && dest_covers(&e.dests, host))
            .collect();
        let mut reals: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for e in &cands {
            if let Some(secret) = self.secrets.plain.read(&e.backend_ref) {
                reals.push((
                    encode_secret(kind, &secret).into_bytes(),
                    e.sentinel.clone().into_bytes(),
                ));
            }
        }
        let sized = r
            .headers()
            .get(hyper::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let whole = kind == BodyKind::Json && sized.is_none_or(|n| n <= BODY_LIMIT);
        if !whole {
            if reals.is_empty() {
                return r.map(|b| b.boxed());
            }
            let (mut parts, body) = r.into_parts();
            parts.headers.remove(hyper::header::CONTENT_LENGTH);
            return Response::from_parts(
                parts,
                crate::swapstream::ReplaceBody::new(body.boxed(), reals).boxed(),
            );
        }
        let (mut parts, body) = r.into_parts();
        let Ok(collected) = http_body_util::Limited::new(body, BODY_LIMIT as usize)
            .collect()
            .await
        else {
            return text(502, MSG_UPSTREAM);
        };
        let mut data = collected.to_bytes().to_vec();
        let mut changed = false;
        for (real, sentinel) in &reals {
            if let Some(n) = replace_bytes(&data, real, sentinel) {
                data = n;
                changed = true;
            }
        }
        if parts.status.is_success()
            && crate::rotate::path_hint(path)
            && let Some(parent) = cands.first()
            && let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&data)
        {
            let (store, sec) = (self.store.clone(), self.secrets.clone());
            let (owner, ws, pname, h) = (parent.owner, ctx.ws.to_string(), parent.name.clone(), host.to_string());
            let out = tokio::task::spawn_blocking(move || {
                let mut swap = |field: &str, value: &str| {
                    crate::rotate::upsert(&store, &sec, owner, &ws, &pname, field, &h, value)
                };
                crate::rotate::walk(&mut v, &mut swap).map(|n| (n, v))
            })
            .await;
            match out {
                Ok(Ok((0, _))) => {}
                Ok(Ok((_, v))) => {
                    if let Ok(b) = serde_json::to_vec(&v) {
                        data = b;
                        changed = true;
                        self.kick();
                    }
                }
                // A credential came back and could not be kept as a placeholder:
                // the guest does not get it.
                _ => {
                    tracing::warn!("interceptor {host}: a credential in the answer could not be stored; answer withheld");
                    return text(502, "msks: the answer carried a credential that could not be kept as a placeholder; it was not delivered.\n");
                }
            }
        }
        if changed && let Ok(v) = HeaderValue::from_str(&data.len().to_string()) {
            parts.headers.insert(hyper::header::CONTENT_LENGTH, v);
        }
        let b = Full::new(Bytes::from(data))
            .map_err(|e| match e {})
            .boxed();
        Response::from_parts(parts, b)
    }

    // ---- upstream -------------------------------------------------------------

    async fn forward(
        &self,
        ctx: &Ctx,
        conn: &Conn,
        host: &str,
        mut req: Request<Body>,
    ) -> io::Result<Response<Incoming>> {
        let port = ctx.dst.port();
        let key = format!("{host}:{port}");
        let mut slot = conn.up.lock().await;
        let reuse = matches!(&*slot, Some((k, s)) if *k == key && !s.is_closed());
        if !reuse {
            let tcp = tokio::time::timeout(Duration::from_secs(15), self.dial(host, ctx.dst))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect"))??;
            let sender = if ctx.sni.is_some() {
                let name = ServerName::try_from(host.to_string())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let cfg = self.upstream.read().unwrap().clone();
                let t = TlsConnector::from(cfg).connect(name, tcp).await?;
                if t.get_ref().1.alpn_protocol() == Some(b"h2".as_slice()) {
                    handshake_h2(t).await?
                } else {
                    Up::H1(handshake(t).await?)
                }
            } else {
                Up::H1(handshake(tcp).await?)
            };
            *slot = Some((key, sender));
        }
        let (_, up) = slot.as_mut().expect("sender");
        let auth = if port == 443 || ctx.sni.is_none() && port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        match up {
            Up::H1(sender) => {
                // An h2 guest request carries no Host and an absolute URI.
                if !req.headers().contains_key(hyper::header::HOST)
                    && let Ok(v) = HeaderValue::from_str(&auth)
                {
                    req.headers_mut().insert(hyper::header::HOST, v);
                }
                if let Some(pq) = req.uri().path_and_query().cloned() {
                    *req.uri_mut() = hyper::Uri::from(pq);
                }
                *req.version_mut() = hyper::Version::HTTP_11;
                sender.send_request(req).await.map_err(io::Error::other)
            }
            Up::H2(sender) => {
                let mut sender = sender.clone();
                drop(slot);
                let (mut parts, body) = req.into_parts();
                strip_hop(&mut parts.headers);
                parts.headers.remove(hyper::header::HOST);
                let pq = parts
                    .uri
                    .path_and_query()
                    .map_or("/".to_string(), |p| p.to_string());
                parts.uri = format!("https://{auth}{pq}")
                    .parse()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                parts.version = hyper::Version::HTTP_2;
                sender
                    .send_request(Request::from_parts(parts, body))
                    .await
                    .map_err(io::Error::other)
            }
        }
    }
}

/// Largest request body we buffer to look for sentinels.
const BODY_LIMIT: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
enum BodyKind {
    Json,
    Form,
    Text,
}

/// The kind of an uncompressed text body (JSON, form, text, event stream).
fn body_kind(h: &hyper::HeaderMap) -> Option<BodyKind> {
    if h.contains_key(hyper::header::CONTENT_ENCODING) {
        return None;
    }
    let ct = h
        .get(hyper::header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .to_ascii_lowercase();
    if ct.starts_with("application/json") || ct.contains("+json") {
        Some(BodyKind::Json)
    } else if ct.starts_with("application/x-www-form-urlencoded") {
        Some(BodyKind::Form)
    } else if ct.starts_with("text/") || ct.starts_with("application/x-ndjson") {
        Some(BodyKind::Text)
    } else {
        None
    }
}

/// `Some` when the body is small, sized, uncompressed text.
fn body_swappable(h: &hyper::HeaderMap) -> Option<(usize, BodyKind)> {
    if h.contains_key(hyper::header::CONTENT_ENCODING) {
        return None;
    }
    let ct = h
        .get(hyper::header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .to_ascii_lowercase();
    let kind = if ct.starts_with("application/json") || ct.contains("+json") {
        BodyKind::Json
    } else if ct.starts_with("application/x-www-form-urlencoded") {
        BodyKind::Form
    } else if ct.starts_with("text/") {
        BodyKind::Text
    } else {
        return None;
    };
    let n: u64 = h
        .get(hyper::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    (n > 0 && n <= BODY_LIMIT).then_some((n as usize, kind))
}

/// The secret as it must appear inside the body: JSON-escaped or
/// percent-encoded so it cannot break the document.
fn encode_secret(kind: BodyKind, secret: &str) -> String {
    match kind {
        BodyKind::Json => {
            let s = serde_json::to_string(secret).unwrap_or_default();
            s.trim_matches('"').to_string()
        }
        BodyKind::Form => {
            let mut o = String::new();
            for b in secret.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    o.push(b as char);
                } else {
                    o.push_str(&format!("%{b:02X}"));
                }
            }
            o
        }
        BodyKind::Text => secret.to_string(),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

async fn handshake<S>(io: S) -> io::Result<hyper::client::conn::http1::SendRequest<Body>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    Ok(sender)
}

async fn handshake_h2<S>(io: S) -> io::Result<Up>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        TokioIo::new(io),
    )
    .await
    .map_err(io::Error::other)?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(Up::H2(sender))
}

#[cfg(test)]
mod tests {
    use super::*;
    use msks_net::consent::Fut;
    use msks_net::consent::QueryDecision;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn dests_match_exact_and_suffix() {
        let d = vec!["api.test".to_string(), ".corp.test".to_string()];
        assert!(dest_covers(&d, "API.test"));
        assert!(!dest_covers(&d, "x.api.test"));
        assert!(dest_covers(&d, "a.corp.test") && dest_covers(&d, "corp.test"));
        assert!(!dest_covers(&d, "evilcorp.test"));
    }

    #[test]
    fn http_rules_match_method_host_path_query() {
        let r = HttpRule::parse("POST api.test/repos/**?force").unwrap();
        assert!(r.matches("POST", "api.test", "/repos/a/b", "force=1"));
        assert!(!r.matches("GET", "api.test", "/repos/a/b", "force=1"));
        assert!(!r.matches("POST", "api.test", "/repos/a", "x=1"));
        let w = HttpRule::parse("*.cdn.test/a/*").unwrap();
        assert!(w.matches("GET", "x.cdn.test", "/a/b", ""));
        assert!(!w.matches("GET", "x.y.cdn.test", "/a/b", ""));
        assert!(!w.matches("GET", "x.cdn.test", "/a/b/c", ""));
        assert!(
            HttpRule::parse("**")
                .unwrap()
                .matches("PUT", "any.test", "/", "")
        );
    }

    #[test]
    fn replaces_every_occurrence() {
        assert_eq!(
            replace_bytes(b"a=S&b=S", b"S", b"xy").unwrap(),
            b"a=xy&b=xy".to_vec()
        );
        assert!(replace_bytes(b"abc", b"S", b"x").is_none());
    }

    #[test]
    fn sni_is_read_from_a_real_client_hello() {
        let cfg = client_config(&[]);
        let name = ServerName::try_from("Hello.Example.test").unwrap();
        let mut c = rustls::ClientConnection::new(cfg, name).unwrap();
        let mut out = Vec::new();
        c.write_tls(&mut out).unwrap();
        assert_eq!(parse_sni(&out).as_deref(), Some("hello.example.test"));
        assert!(parse_sni(b"GET / HTTP/1.1\r\n").is_none());
        assert!(parse_sni(&out[..10]).is_none());
    }

    #[test]
    fn allow_list_covers_names_and_addresses() {
        let p = EgressPolicy::new(
            "w",
            "static",
            &[
                "api.test:443".to_string(),
                "**.cdn.test".to_string(),
                "10.1.0.0/16".to_string(),
            ],
        );
        assert!(allowlisted(&p, "api.test", 443));
        assert!(!allowlisted(&p, "api.test", 80));
        assert!(!allowlisted(&p, "other.test", 443));
        assert!(allowlisted(&p, "10.1.2.3", 80));
        assert!(!allowlisted(&p, "10.2.2.3", 80));
    }

    struct Port(EgressPolicy);
    impl ConsentPort for Port {
        fn policy(&self, _: &str) -> EgressPolicy {
            self.0.clone()
        }
        fn classify(&self, _: &str, _: &str) -> Fut<QueryDecision> {
            Box::pin(async { QueryDecision::Record })
        }
        fn remembered(&self, _: &str, _: Option<&str>, _: u16) -> Option<Verdict> {
            None
        }
        fn hold(&self, _: &str, _: &str, _: u16) -> Fut<Verdict> {
            Box::pin(async { Verdict::Deny { ttl: 1.0 } })
        }
    }

    const SENT: &str = "mskssec1_testsentinel";

    fn setup(mode: &str, warm: bool) -> (Arc<Interceptor>, tempfile::TempDir) {
        setup_with(mode, warm, NetSettings::default())
    }

    fn setup_with(
        mode: &str,
        warm: bool,
        settings: NetSettings,
    ) -> (Arc<Interceptor>, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("db")).unwrap();
        let hub = EventHub::new();
        let secrets = Arc::new(SecretState::new(3600));
        let ic = Interceptor::new(
            store.clone(),
            hub,
            Arc::new(Port(EgressPolicy::new("w", mode, &[]))),
            None,
            secrets.clone(),
            settings,
            d.path(),
        )
        .unwrap();
        store
            .create_placeholder(&msks_store::secrets::PlaceholderIn {
                owner_uid: Some(1),
                workspaces: &[],
                name: "tok",
                sentinel: SENT,
                dests: &["up.test".to_string()],
                backend_ref: "REF",
                expires_at: None,
            })
            .unwrap();
        if warm {
            secrets
                .plain
                .store([("REF".to_string(), "s3cret".to_string())]);
        }
        ic.entries.write().unwrap().insert(
            "w".into(),
            Arc::new(vec![Entry {
                id: 1,
                name: "tok".into(),
                sentinel: SENT.into(),
                backend_ref: "REF".into(),
                owner: 1,
                dests: vec!["up.test".into()],
                covers: true,
            }]),
        );
        (ic, d)
    }

    /// An upstream that records the request it gets and answers 200.
    async fn upstream() -> (SocketAddrV4, tokio::sync::oneshot::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(a) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = vec![0u8; 4096];
            let n = s.read(&mut b).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&b[..n]).into_owned());
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        (a, rx)
    }

    async fn through(ic: Arc<Interceptor>, dst: SocketAddrV4) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            ic.serve_conn("w".into(), s, dst).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /p?k={SENT} HTTP/1.1\r\nHost: up.test\r\nAuthorization: Bearer {SENT}\r\nConnection: close\r\n\r\n"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out).await;
        out
    }

    #[tokio::test]
    async fn plain_request_gets_the_secret_in_header_and_query() {
        let (ic, _d) = setup("allow", true);
        let (dst, rx) = upstream().await;
        let out = through(ic, dst).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = rx.await.unwrap();
        assert!(seen.contains("GET /p?k=s3cret "), "{seen}");
        assert!(seen.to_lowercase().contains("authorization: bearer s3cret"));
        assert!(!seen.contains(SENT));
    }

    #[tokio::test]
    async fn json_body_gets_the_secret_and_a_new_length() {
        let (ic, _d) = setup("allow", true);
        let (dst, rx) = upstream().await;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            ic.serve_conn("w".into(), s, dst).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        let body = format!("{{\"refresh_token\":\"{SENT}\"}}");
        let req = format!(
            "POST /t HTTP/1.1\r\nHost: up.test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = rx.await.unwrap();
        assert!(seen.ends_with("{\"refresh_token\":\"s3cret\"}"), "{seen}");
        assert!(seen.to_lowercase().contains("content-length: 26\r\n"), "{seen}");
        assert!(!seen.contains(SENT));
    }

    #[tokio::test]
    async fn an_echoed_secret_is_turned_back_into_the_placeholder() {
        let (ic, _d) = setup("allow", true);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(dst) = l.local_addr().unwrap() else {
            unreachable!()
        };
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = vec![0u8; 4096];
            let n = s.read(&mut b).await.unwrap();
            let seen = String::from_utf8_lossy(&b[..n]).into_owned();
            assert!(!seen.to_lowercase().contains("accept-encoding"));
            let body = "{\"echo\":\"s3cret\"}";
            let r = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(r.as_bytes()).await.unwrap();
        });
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l2.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l2.accept().await.unwrap();
            ic.serve_conn("w".into(), s, dst).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /p HTTP/1.1\r\nHost: up.test\r\nAuthorization: Bearer {SENT}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out).await;
        assert!(out.ends_with(&format!("{{\"echo\":\"{SENT}\"}}")), "{out}");
        assert!(!out.contains("s3cret"), "{out}");
    }

    /// Serve one connection through the interceptor and write `chunks` to it
    /// with a pause between them; return what the client got back.
    async fn drive(ic: Arc<Interceptor>, dst: SocketAddrV4, chunks: Vec<String>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            ic.serve_conn("w".into(), s, dst).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        for ch in chunks {
            c.write_all(ch.as_bytes()).await.unwrap();
            c.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        let mut out = String::new();
        let _ = c.read_to_string(&mut out).await;
        out
    }

    #[tokio::test]
    async fn chunked_request_with_a_split_sentinel_reaches_upstream_real() {
        let (ic, _d) = setup("allow", true);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(dst) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut all = Vec::new();
            let mut b = vec![0u8; 4096];
            while !String::from_utf8_lossy(&all).contains("0\r\n\r\n") {
                let n = s.read(&mut b).await.unwrap();
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&b[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&all).into_owned());
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let (a, b) = SENT.split_at(9);
        let out = drive(
            ic,
            dst,
            vec![
                "POST /t HTTP/1.1\r\nHost: up.test\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".into(),
                format!("{:x}\r\n{{\"k\":\"{a}\r\n", a.len() + 6),
                format!("{:x}\r\n{b}\"}}\r\n", b.len() + 2),
                "0\r\n\r\n".into(),
            ],
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = rx.await.unwrap();
        assert!(seen.contains("s3cret"), "{seen}");
        assert!(!seen.contains(SENT) && !seen.contains(a), "{seen}");
    }

    #[tokio::test]
    async fn sse_response_with_a_split_secret_shows_the_placeholder() {
        let (ic, _d) = setup("allow", true);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(dst) = l.local_addr().unwrap() else {
            unreachable!()
        };
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = vec![0u8; 4096];
            let _ = s.read(&mut b).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            for part in ["data: s3", "cr", "et done\n\n"] {
                s.write_all(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes())
                    .await
                    .unwrap();
                s.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
            s.write_all(b"0\r\n\r\n").await.unwrap();
        });
        let out = drive(
            ic,
            dst,
            vec![format!(
                "GET /s HTTP/1.1\r\nHost: up.test\r\nAuthorization: Bearer {SENT}\r\nConnection: close\r\n\r\n"
            )],
        )
        .await;
        assert!(out.contains(SENT), "{out}");
        assert!(!out.contains("s3cret"), "{out}");
    }

    #[tokio::test]
    async fn large_body_gets_the_secret_by_streaming() {
        let (ic, _d) = setup("allow", true);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(dst) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut all = Vec::new();
            let mut b = vec![0u8; 65536];
            loop {
                let n = s.read(&mut b).await.unwrap();
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&b[..n]);
                if all.ends_with(b"0\r\n\r\n") {
                    break;
                }
            }
            let _ = tx.send(all);
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let body = format!("{}{SENT}END", "x".repeat(1_200_000));
        let out = drive(
            ic,
            dst,
            vec![format!(
                "POST /big HTTP/1.1\r\nHost: up.test\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )],
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = String::from_utf8_lossy(&rx.await.unwrap()).into_owned();
        assert!(seen.contains("s3cretEND"));
        assert!(!seen.contains(SENT));
    }

    #[test]
    fn body_swap_applies_to_small_uncompressed_text_only() {
        let h = |ct: &str, cl: &str, enc: Option<&str>| {
            let mut m = hyper::HeaderMap::new();
            m.insert("content-type", ct.parse().unwrap());
            m.insert("content-length", cl.parse().unwrap());
            if let Some(e) = enc {
                m.insert("content-encoding", e.parse().unwrap());
            }
            m
        };
        assert_eq!(
            body_swappable(&h("application/json; charset=utf-8", "10", None)),
            Some((10, BodyKind::Json))
        );
        assert!(body_swappable(&h("application/octet-stream", "10", None)).is_none());
        assert!(body_swappable(&h("application/json", "10", Some("gzip"))).is_none());
        assert!(body_swappable(&h("application/json", "9999999", None)).is_none());
        let mut nolen = h("application/json", "1", None);
        nolen.remove("content-length");
        assert!(body_swappable(&nolen).is_none());
    }

    #[test]
    fn secrets_are_escaped_for_the_body_they_land_in() {
        assert_eq!(encode_secret(BodyKind::Json, "a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(encode_secret(BodyKind::Form, "a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(encode_secret(BodyKind::Text, "a b"), "a b");
    }

    async fn with_rules(deny: &[&str], allow: &[&str]) -> String {
        let (ic, _d) = setup_with(
            "allow",
            true,
            NetSettings {
                http_deny: deny.iter().map(|s| s.to_string()).collect(),
                http_allow: allow.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        );
        let (dst, _rx) = upstream().await;
        through(ic, dst).await
    }

    #[test]
    fn http_rules_open_up_only_the_hosts_they_name() {
        let (ic, _d) = setup_with("allow", true, NetSettings::default());
        assert!(!ic.rules_cover("w", "api.test") && !ic.rules_cover("w", ""));
        ic.set_http_rules(
            &["x@a.test/p".into()],
            &["*.b.test/ok".into()],
            &["c.test K: v".into()],
        );
        assert!(
            !ic.rules_cover("w", "a.test"),
            "scoped to another workspace"
        );
        assert!(ic.rules_cover("x", "a.test"));
        assert!(ic.rules_cover("w", "api.b.test"));
        assert!(ic.rules_cover("w", "c.test"));
        assert!(!ic.rules_cover("w", "d.test"));
        assert!(
            ic.rules_cover("w", ""),
            "any rule in scope arms the workspace"
        );
    }

    #[test]
    fn inject_rules_parse() {
        let i = parse_inject("api.test X-Key: abc@def").unwrap();
        assert!(i.ws.is_none() && i.host == "api.test" && i.value == "abc@def");
        let i = parse_inject("w1@*.test Authorization: Bearer t").unwrap();
        assert_eq!(i.ws.as_deref(), Some("w1"));
        assert_eq!(i.value, "Bearer t");
        assert!(parse_inject("nohostonly").is_none());
    }

    #[tokio::test]
    async fn injected_header_reaches_upstream_and_only_for_its_scope() {
        let (ic, _d) = setup_with(
            "allow",
            true,
            NetSettings {
                http_headers: vec![
                    "up.test X-Svc: s3cr3t".into(),
                    "other@up.test X-Other: no".into(),
                ],
                ..Default::default()
            },
        );
        let (dst, rx) = upstream().await;
        let out = through(ic, dst).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = rx.await.unwrap().to_lowercase();
        assert!(seen.contains("x-svc: s3cr3t"), "{seen}");
        assert!(!seen.contains("x-other"), "{seen}");
    }

    #[tokio::test]
    async fn http_rules_reload_without_a_restart() {
        let (ic, _d) = setup_with("allow", true, NetSettings::default());
        let (dst, _rx) = upstream().await;
        assert!(through(ic.clone(), dst).await.starts_with("HTTP/1.1 200"));
        ic.set_http_rules(&["up.test/p".to_string()], &[], &[]);
        let (dst2, _rx2) = upstream().await;
        assert!(through(ic.clone(), dst2).await.starts_with("HTTP/1.1 403"));
        ic.set_http_rules(&[], &[], &[]);
        let (dst3, _rx3) = upstream().await;
        assert!(through(ic, dst3).await.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn http_allow_rules_narrow_a_host_and_scope_to_workspaces() {
        // An allow rule for the host that does not match the request: denied.
        let o = with_rules(&[], &["GET up.test/other"]).await;
        assert!(
            o.starts_with("HTTP/1.1 403") && o.contains("no HTTP allow rule"),
            "{o}"
        );
        // Matching allow rule: through.
        let o = with_rules(&[], &["up.test/p"]).await;
        assert!(o.starts_with("HTTP/1.1 200"), "{o}");
        // An allow rule for another workspace, or another host, is not relevant.
        let o = with_rules(&[], &["x@up.test/other", "elsewhere.test/zzz"]).await;
        assert!(o.starts_with("HTTP/1.1 200"), "{o}");
        // Deny scoped to this workspace bites; to another one does not.
        let o = with_rules(&["w@up.test/p"], &[]).await;
        assert!(
            o.starts_with("HTTP/1.1 403") && o.contains("HTTP rule"),
            "{o}"
        );
        let o = with_rules(&["x@up.test/p"], &[]).await;
        assert!(o.starts_with("HTTP/1.1 200"), "{o}");
    }

    #[test]
    fn scoped_rules_parse() {
        let (w, r) = scoped_rule("abc123@POST api.test/x").unwrap();
        assert_eq!(w.as_deref(), Some("abc123"));
        assert_eq!(r.method.as_deref(), Some("POST"));
        let (w, _) = scoped_rule("api.test/x").unwrap();
        assert!(w.is_none());
    }

    #[tokio::test]
    async fn cold_cache_answers_423_and_forwards_nothing() {
        let (ic, _d) = setup("allow", false);
        let (dst, _rx) = upstream().await;
        let out = through(ic, dst).await;
        assert!(out.starts_with("HTTP/1.1 423"), "{out}");
        assert!(out.contains("locked"));
    }

    #[tokio::test]
    async fn gated_workspace_without_a_rule_gets_403() {
        let (ic, _d) = setup("static", true);
        let (dst, _rx) = upstream().await;
        let out = through(ic, dst).await;
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
        assert!(out.contains("msks egress allow"), "the 403 says how to allow the host: {out}");
    }

    #[tokio::test]
    async fn https_probe_end_to_end() {
        probe_case(false).await;
    }

    #[tokio::test]
    async fn https_probe_over_h2() {
        probe_case(true).await;
    }

    #[tokio::test]
    async fn websocket_upgrade_is_spliced() {
        let (ic, _d) = setup("allow", true);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(dst) = l.local_addr().unwrap() else {
            unreachable!()
        };
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = vec![0u8; 4096];
            let n = s.read(&mut b).await.unwrap();
            let seen = String::from_utf8_lossy(&b[..n]).to_lowercase();
            assert!(seen.contains("upgrade: websocket"), "{seen}");
            assert!(seen.contains("authorization: bearer s3cret"), "{seen}");
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .await
            .unwrap();
            let n = s.read(&mut b).await.unwrap();
            s.write_all(&b[..n]).await.unwrap();
        });
        let m = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = m.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = m.accept().await.unwrap();
            ic.serve_conn("w".into(), s, dst).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: up.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nAuthorization: Bearer {SENT}\r\n\r\n"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 512];
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = c.read(&mut b).await.unwrap();
            assert!(n > 0, "closed: {}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&b[..n]);
        }
        assert!(String::from_utf8_lossy(&got).starts_with("HTTP/1.1 101"));
        c.write_all(b"frame-bytes").await.unwrap();
        let mut echo = [0u8; 11];
        c.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"frame-bytes");
    }

    async fn probe_case(h2: bool) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("db")).unwrap();
        let secrets = Arc::new(SecretState::new(3600));
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let probe_port = free.local_addr().unwrap().port();
        drop(free);
        let settings = NetSettings {
            probe_port,
            ..Default::default()
        };
        let ic = Interceptor::new(
            store.clone(),
            EventHub::new(),
            Arc::new(Port(EgressPolicy::new("w", "allow", &[]))),
            None,
            secrets.clone(),
            settings,
            d.path(),
        )
        .unwrap();
        store
            .create_placeholder(&msks_store::secrets::PlaceholderIn {
                owner_uid: Some(1),
                workspaces: &[],
                name: "probe",
                sentinel: SENT,
                dests: &[PROBE_HOST.to_string()],
                backend_ref: "PREF",
                expires_at: None,
            })
            .unwrap();
        secrets
            .plain
            .store([("PREF".to_string(), "bXNrczptc2tz".to_string())]);
        ic.entries.write().unwrap().insert(
            "w".into(),
            Arc::new(vec![Entry {
                id: 1,
                name: "probe".into(),
                sentinel: SENT.into(),
                backend_ref: "PREF".into(),
                owner: 1,
                dests: vec![PROBE_HOST.into()],
                covers: true,
            }]),
        );
        ic.start_probe().await;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let ic2 = ic.clone();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            ic2.serve_conn(
                "w".into(),
                s,
                SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 443),
            )
            .await;
        });
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(pem_chain(&ic.ca_pem()));
        let mut cc = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cc.alpn_protocols = vec![if h2 {
            b"h2".to_vec()
        } else {
            b"http/1.1".to_vec()
        }];
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut t = TlsConnector::from(Arc::new(cc))
            .connect(ServerName::try_from(PROBE_HOST).unwrap(), tcp)
            .await
            .unwrap();
        if h2 {
            assert_eq!(t.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            let (mut sender, conn) = hyper::client::conn::http2::handshake(
                hyper_util::rt::TokioExecutor::new(),
                TokioIo::new(t),
            )
            .await
            .unwrap();
            tokio::spawn(conn);
            let req = Request::builder()
                .uri(format!("https://{PROBE_HOST}/"))
                .header("authorization", format!("Basic {SENT}"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), 200);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"ok");
            return;
        }
        // The credential only in the body (no Authorization): swapped on the way in,
        // and the probe's echo comes back scrubbed to the sentinel.
        let body = format!("token={SENT}");
        let req = format!(
            "POST /body HTTP/1.1\r\nHost: {PROBE_HOST}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        t.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = t.read_to_string(&mut out).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(out.contains(&format!("got:token={SENT}")), "{out}");
        assert!(!out.contains("bXNrczptc2tz"), "{out}");
    }
}
