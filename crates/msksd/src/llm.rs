//! The workspace LLM proxy (original: `llm/*`, built on LiteLLM; here a
//! direct forwarder for OpenAI-compatible and Anthropic upstreams).
//!
//! The daemon holds provider keys and the model list (`llm_models` /
//! `MSKSD_LLM_MODELS`); each attached workspace reaches a listener on its own
//! tap (`tap_ip:llm_port`) and never sees a key. The upstream connection is
//! made by the daemon, so it is independent of the workspace's egress
//! consent. Served: `GET /v1/models`, `POST /v1/chat/completions`,
//! `POST /v1/embeddings` (OpenAI-shaped entries) and `POST /v1/messages`
//! (Anthropic-shaped entries); `/v1` is optional. A request in the other
//! shape than the entry is translated (`llm_xlate`, streaming included);
//! an entry may carry `rpm` (requests per minute, 429 beyond it).

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use msks_net::manager::NetManager;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use crate::llm_xlate as xl;

type Body = BoxBody<Bytes, hyper::Error>;

const MAX_BODY: usize = 32 * 1024 * 1024;

const PROVIDER_DEFAULTS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("anthropic", "https://api.anthropic.com/v1"),
    ("cohere", "https://api.cohere.ai/v1"),
    ("mistral", "https://api.mistral.ai/v1"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("together_ai", "https://api.together.xyz/v1"),
    ("deepseek", "https://api.deepseek.com/v1"),
    ("fireworks_ai", "https://api.fireworks.ai/inference/v1"),
    // Servers on the host itself (no key, plain HTTP): the daemon reaches them on loopback.
    ("ollama", "http://127.0.0.1:11434/v1"),
    ("llamacpp", "http://127.0.0.1:8080/v1"),
    ("lm_studio", "http://127.0.0.1:1234/v1"),
    ("vllm", "http://127.0.0.1:8000/v1"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    /// The logical name a workspace asks for.
    pub name: String,
    pub provider: String,
    /// The model id sent upstream.
    pub model: String,
    pub base: String,
    pub key: String,
    /// Requests per minute allowed for this entry.
    pub rpm: Option<u32>,
}

impl Model {
    fn anthropic(&self) -> bool {
        self.provider == "anthropic"
    }
}

// ---- configuration --------------------------------------------------------

/// `file:` / `cmd:` indirection on a secret-bearing value.
fn resolve(value: &str, what: &str) -> Result<String, String> {
    if let Some(p) = value.strip_prefix("file:") {
        return std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("{what}: cannot read file: reference ({e})"));
    }
    if let Some(c) = value.strip_prefix("cmd:") {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(c)
            .output()
            .map_err(|e| format!("{what}: cmd: reference failed ({e})"))?;
        if !out.status.success() {
            return Err(format!("{what}: cmd: reference exited {}", out.status));
        }
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    Ok(value.to_string())
}

/// `(model, api_base, api_key)` of one `provider/model:api_base:api_key`.
pub fn split_entry(entry: &str) -> (String, String, String) {
    let Some(first) = entry.find(':') else {
        return (entry.into(), String::new(), String::new());
    };
    let model = entry[..first].to_string();
    let rest = &entry[first + 1..];
    let marker = ["file:", "cmd:"].iter().filter_map(|m| rest.rfind(m)).max();
    match marker {
        Some(0) => return (model, String::new(), rest.into()),
        Some(i) => return (model, rest[..i - 1].into(), rest[i..].into()),
        None => {}
    }
    let last = rest.rfind(':');
    let sep = match (rest.find("://"), last) {
        (_, None) => None,
        (None, l) => l,
        (Some(s), Some(l)) => match rest[s + 3..].find('/') {
            Some(p) if l >= s + 3 + p => Some(l),
            _ => None,
        },
    };
    match sep {
        None => (model, rest.into(), String::new()),
        Some(i) => (model, rest[..i].into(), rest[i + 1..].into()),
    }
}

fn build(
    name: Option<String>,
    litellm_model: &str,
    base: &str,
    key: &str,
    rpm: Option<u32>,
    what: &str,
) -> Result<Model, String> {
    let (provider, model) = match litellm_model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (String::new(), litellm_model.to_string()),
    };
    let base = if base.is_empty() {
        PROVIDER_DEFAULTS
            .iter()
            .find(|(p, _)| *p == provider)
            .map(|(_, b)| b.to_string())
            .unwrap_or_default()
    } else {
        resolve(base, what)?
    };
    let key = if key.is_empty() {
        String::new()
    } else {
        resolve(key, what)?
    };
    let provider = if provider.is_empty() && base.contains("anthropic") {
        "anthropic".to_string()
    } else if provider.is_empty() {
        "openai".to_string()
    } else {
        provider
    };
    Ok(Model {
        name: name.unwrap_or_else(|| model.clone()),
        provider,
        model,
        base: base.trim_end_matches('/').to_string(),
        key,
        rpm,
    })
}

/// The model list from `MSKSD_LLM_MODELS`: a JSON list (the YAML config
/// arrives so) or the comma-separated string grammar.
pub fn parse_models(spec: &str) -> Result<Vec<Model>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<Value> = if spec.starts_with('[') {
        serde_json::from_str(spec).map_err(|e| format!("llm_models: {e}"))?
    } else {
        spec.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.into()))
            .collect()
    };
    let mut out = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let what = format!("llm_models[{i}]");
        match it {
            Value::String(s) => {
                let (m, b, k) = split_entry(s);
                out.push(build(None, &m, &b, &k, None, &what)?);
            }
            Value::Object(o) => {
                let norm = |m: &serde_json::Map<String, Value>, k: &str| -> Option<String> {
                    m.iter()
                        .find(|(n, _)| n.replace('-', "_") == k)
                        .and_then(|(_, v)| v.as_str().map(String::from))
                };
                let params = o
                    .iter()
                    .find(|(n, _)| {
                        matches!(n.replace('-', "_").as_str(), "params" | "litellm_params")
                    })
                    .and_then(|(_, v)| v.as_object().cloned())
                    .unwrap_or_default();
                let get = |k: &str| norm(&params, k).unwrap_or_default();
                let num = |m: &serde_json::Map<String, Value>| {
                    m.iter()
                        .find(|(n, _)| n.as_str() == "rpm")
                        .and_then(|(_, v)| v.as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                };
                out.push(build(
                    norm(o, "model_name"),
                    &get("model"),
                    &get("api_base"),
                    &get("api_key"),
                    num(&params).or_else(|| num(o)),
                    &what,
                )?);
            }
            _ => return Err(format!("{what}: must be a string or a mapping")),
        }
    }
    let star = out.iter().filter(|m| m.name == "*").count();
    if star > 0 && out.len() > 1 {
        return Err("llm_models: a `*` passthrough entry must be the only entry".into());
    }
    if out.iter().any(|m| m.base.is_empty()) {
        return Err("llm_models: an entry has no api_base and its provider has no default".into());
    }
    Ok(out)
}

// ---- the proxy ---------------------------------------------------------------

struct Listener {
    ip: Ipv4Addr,
    handle: JoinHandle<()>,
}

pub struct Llm {
    models: std::sync::RwLock<Arc<Vec<Model>>>,
    port: u16,
    net: Option<Arc<NetManager>>,
    tls: Arc<rustls::ClientConfig>,
    listeners: Mutex<HashMap<String, Listener>>,
    hits: Mutex<HashMap<String, std::collections::VecDeque<std::time::Instant>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    OpenAi,
    Anthropic,
}

fn json_error(shape: Shape, status: u16, kind: &str, msg: &str) -> Response<Body> {
    let body = match shape {
        Shape::OpenAi => json!({"error": {"message": msg, "type": kind, "code": status}}),
        Shape::Anthropic => json!({"type": "error", "error": {"type": kind, "message": msg}}),
    };
    let mut r = Response::new(
        Full::new(Bytes::from(body.to_string()))
            .map_err(|never| match never {})
            .boxed(),
    );
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

impl Llm {
    pub fn new(models: Vec<Model>, port: u16, net: Option<Arc<NetManager>>) -> Arc<Self> {
        Arc::new(Self {
            models: std::sync::RwLock::new(Arc::new(models)),
            port,
            net,
            tls: crate::interceptor::client_config(&[]),
            listeners: Default::default(),
            hits: Default::default(),
        })
    }

    pub fn enabled(&self) -> bool {
        !self.models().is_empty()
    }

    fn models(&self) -> Arc<Vec<Model>> {
        self.models.read().unwrap().clone()
    }

    /// Replace the model list (SIGHUP reload).
    pub fn set_models(&self, models: Vec<Model>) {
        *self.models.write().unwrap() = Arc::new(models);
    }

    fn passthrough(&self) -> bool {
        let m = self.models();
        m.len() == 1 && m[0].name == "*"
    }

    /// The entry for a requested model name: by name, else the first.
    fn pick(&self, name: &str) -> Model {
        let ms = self.models();
        ms.iter().find(|m| m.name == name).unwrap_or(&ms[0]).clone()
    }

    /// Keep one listener per attached workspace, on its tap.
    pub fn spawn(self: &Arc<Self>) {
        if self.net.is_none() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                me.reconcile().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    async fn reconcile(self: &Arc<Self>) {
        let Some(net) = &self.net else { return };
        let attached = if self.enabled() {
            net.attached()
        } else {
            Vec::new()
        };
        let mut ls = self.listeners.lock().unwrap();
        ls.retain(|ws, l| {
            let keep = attached.iter().any(|(w, a, _)| w == ws && a.tap_ip == l.ip);
            if !keep {
                l.handle.abort();
            }
            keep && !l.handle.is_finished()
        });
        for (ws, att, _) in attached {
            if ls.contains_key(&ws) {
                continue;
            }
            let std_l = match std::net::TcpListener::bind((att.tap_ip, self.port)) {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("llm bind {}:{}: {e}", att.tap_ip, self.port);
                    continue;
                }
            };
            let _ = std_l.set_nonblocking(true);
            let Ok(l) = TcpListener::from_std(std_l) else {
                continue;
            };
            let me = self.clone();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((s, _)) = l.accept().await else { break };
                    tokio::spawn(me.clone().serve_conn(s));
                }
            });
            ls.insert(
                ws,
                Listener {
                    ip: att.tap_ip,
                    handle,
                },
            );
        }
    }

    pub async fn serve_conn(self: Arc<Self>, tcp: TcpStream) {
        let svc = service_fn(move |req| {
            let me = self.clone();
            async move { Ok::<_, Infallible>(me.handle(req).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(tcp), svc)
            .await;
    }

    async fn handle(&self, req: Request<Incoming>) -> Response<Body> {
        let path = req.uri().path().to_string();
        let path = path.strip_prefix("/v1").unwrap_or(&path).to_string();
        match (req.method().clone(), path.as_str()) {
            (Method::GET, "/models") => self.models_list().await,
            (Method::POST, "/chat/completions" | "/embeddings") => {
                self.proxy(req, Shape::OpenAi, &path).await
            }
            (Method::POST, "/messages") => self.proxy(req, Shape::Anthropic, &path).await,
            _ => json_error(Shape::OpenAi, 404, "not_found_error", "Not Found"),
        }
    }

    async fn models_list(&self) -> Response<Body> {
        if self.passthrough() {
            let m = self.models()[0].clone();
            return match self
                .send(
                    &m,
                    Method::GET,
                    "/models",
                    Bytes::new(),
                    &HeaderMap::new(),
                    Shape::OpenAi,
                )
                .await
            {
                Ok(r) => r.map(|b| b.boxed()),
                Err(e) => json_error(Shape::OpenAi, 502, "api_error", &format!("upstream: {e}")),
            };
        }
        let data: Vec<Value> = self
            .models()
            .iter()
            .map(|m| json!({"id": m.name, "object": "model", "created": 0, "owned_by": m.provider}))
            .collect();
        let mut r = Response::new(
            Full::new(Bytes::from(
                json!({"object": "list", "data": data}).to_string(),
            ))
            .map_err(|never| match never {})
            .boxed(),
        );
        r.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        r
    }

    async fn proxy(&self, req: Request<Incoming>, shape: Shape, path: &str) -> Response<Body> {
        let (parts, body) = req.into_parts();
        let bytes = match Limited::new(body, MAX_BODY).collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => {
                return json_error(shape, 413, "request_too_large", "request body too large");
            }
        };
        let mut body_json: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return json_error(shape, 400, "invalid_request_error", "body must be JSON"),
        };
        let asked = body_json["model"].as_str().unwrap_or("").to_string();
        if !self.enabled() {
            return json_error(shape, 404, "not_found_error", "no models configured");
        }
        let m = self.pick(&asked);
        let m = &m;
        if let Some(limit) = m.rpm {
            let now = std::time::Instant::now();
            let mut h = self.hits.lock().unwrap();
            let q = h.entry(m.name.clone()).or_default();
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
            {
                q.pop_front();
            }
            if q.len() >= limit as usize {
                return json_error(
                    shape,
                    429,
                    "rate_limit_error",
                    &format!(
                        "rate limit of {limit} requests per minute reached for `{}`",
                        m.name
                    ),
                );
            }
            q.push_back(now);
        }
        let ushape = if m.anthropic() {
            Shape::Anthropic
        } else {
            Shape::OpenAi
        };
        let translate = !self.passthrough() && ushape != shape;
        if translate && path == "/embeddings" {
            return json_error(
                shape,
                400,
                "invalid_request_error",
                &format!("model `{}` is an Anthropic entry: no embeddings", m.name),
            );
        }
        let (upath, out) = if self.passthrough() {
            (path.to_string(), bytes)
        } else if translate {
            let b = if ushape == Shape::Anthropic {
                xl::openai_to_anthropic_req(&body_json, &m.model)
            } else {
                xl::anthropic_to_openai_req(&body_json, &m.model)
            };
            let up = if ushape == Shape::Anthropic {
                "/messages"
            } else {
                "/chat/completions"
            };
            (up.to_string(), Bytes::from(b.to_string()))
        } else {
            if let Some(o) = body_json.as_object_mut() {
                o.insert("model".into(), Value::String(m.model.clone()));
            }
            (path.to_string(), Bytes::from(body_json.to_string()))
        };
        match self
            .send(m, Method::POST, &upath, out, &parts.headers, ushape)
            .await
        {
            Ok(r) if translate => {
                translate_response(
                    r,
                    shape,
                    &asked_name(&asked, m),
                    body_json["stream"] == true,
                )
                .await
            }
            Ok(r) => r.map(|b| b.boxed()),
            Err(e) => {
                tracing::warn!("llm upstream {}: {e}", m.name);
                json_error(shape, 502, "api_error", "the upstream could not be reached")
            }
        }
    }

    async fn send(
        &self,
        m: &Model,
        method: Method,
        path: &str,
        body: Bytes,
        from: &HeaderMap,
        shape: Shape,
    ) -> io::Result<Response<Incoming>> {
        let url = format!("{}{path}", m.base);
        let uri: hyper::Uri = url
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{e}")))?;
        let https = uri.scheme_str() == Some("https");
        let host = uri.host().unwrap_or("").to_string();
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let tcp = tokio::time::timeout(
            Duration::from_secs(15),
            crate::upstream::connect(host.as_str(), port),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect"))??;
        let mut b = Request::builder()
            .method(method.clone())
            .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
            .header(hyper::header::HOST, host.as_str());
        if method == Method::POST {
            b = b
                .header(CONTENT_TYPE, "application/json")
                .header(hyper::header::CONTENT_LENGTH, body.len());
        }
        if !m.key.is_empty() {
            b = match shape {
                Shape::Anthropic => b.header("x-api-key", m.key.as_str()),
                Shape::OpenAi => b.header("authorization", format!("Bearer {}", m.key)),
            };
        }
        if shape == Shape::Anthropic {
            let ver = from
                .get("anthropic-version")
                .cloned()
                .unwrap_or(HeaderValue::from_static("2023-06-01"));
            b = b.header("anthropic-version", ver);
            if let Some(beta) = from.get("anthropic-beta") {
                b = b.header("anthropic-beta", beta.clone());
            }
        }
        let req = b
            .body(Full::new(body))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if https {
            let name = rustls::pki_types::ServerName::try_from(host)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let t = TlsConnector::from(self.tls.clone())
                .connect(name, tcp)
                .await?;
            roundtrip(t, req).await
        } else {
            roundtrip(tcp, req).await
        }
    }
}

/// The name the guest asked for (or the entry's logical name).
fn asked_name(asked: &str, m: &Model) -> String {
    if asked.is_empty() {
        m.name.clone()
    } else {
        asked.to_string()
    }
}

/// A body fed by a channel (the translated SSE stream).
struct ChanBody(tokio::sync::mpsc::Receiver<Bytes>);

impl hyper::body::Body for ChanBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|o| o.map(|b| Ok(hyper::body::Frame::data(b))))
    }
}

/// Turn an upstream answer in the other shape into the one the guest speaks.
/// `shape` is the guest's.
async fn translate_response(
    r: Response<Incoming>,
    shape: Shape,
    asked: &str,
    stream: bool,
) -> Response<Body> {
    let status = r.status();
    let (_, mut body) = r.into_parts();
    if status.is_success() && stream {
        let dir = if shape == Shape::OpenAi {
            xl::Dir::AnthropicToOpenAi
        } else {
            xl::Dir::OpenAiToAnthropic
        };
        let mut conv = xl::Sse::new(dir, asked);
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
        tokio::spawn(async move {
            while let Some(Ok(f)) = body.frame().await {
                if let Some(d) = f.data_ref() {
                    let out = conv.feed(d);
                    if !out.is_empty() && tx.send(Bytes::from(out)).await.is_err() {
                        return;
                    }
                }
            }
            let out = conv.finish();
            if !out.is_empty() {
                let _ = tx.send(Bytes::from(out)).await;
            }
        });
        let mut resp = Response::new(ChanBody(rx).map_err(|n| match n {}).boxed());
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        resp.headers_mut().insert(
            hyper::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
        return resp;
    }
    let Ok(all) = Limited::new(body, MAX_BODY).collect().await else {
        return json_error(shape, 502, "api_error", "the upstream answer was cut");
    };
    let bytes = all.to_bytes();
    if !status.is_success() {
        let (kind, msg) = xl::error_of(&bytes);
        return json_error(shape, status.as_u16(), &kind, &msg);
    }
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return json_error(shape, 502, "api_error", "the upstream answer is not JSON");
    };
    let out = if shape == Shape::OpenAi {
        xl::anthropic_resp_to_openai(&v, asked)
    } else {
        xl::openai_resp_to_anthropic(&v, asked)
    };
    let mut resp = Response::new(
        Full::new(Bytes::from(out.to_string()))
            .map_err(|n| match n {})
            .boxed(),
    );
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

async fn roundtrip<S>(io: S, req: Request<Full<Bytes>>) -> io::Result<Response<Incoming>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.send_request(req).await.map_err(io::Error::other)
}

    #[test]
    fn local_servers_default_to_loopback_without_a_key() {
        let m = parse_models("ollama/llama3").unwrap();
        assert_eq!(m[0].base, "http://127.0.0.1:11434/v1");
        assert_eq!(m[0].model, "llama3");
        assert!(m[0].key.is_empty());
        let m = parse_models("llamacpp/qwen:http://10.0.0.5:9000/v1").unwrap();
        assert_eq!(m[0].base, "http://10.0.0.5:9000/v1");
    }

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn entry_grammar_splits_like_the_original() {
        assert_eq!(
            split_entry("openai/gpt-4o::file:/etc/msks/openai.key"),
            (
                "openai/gpt-4o".into(),
                "".into(),
                "file:/etc/msks/openai.key".into()
            )
        );
        assert_eq!(
            split_entry("openai/gpt-4o:https://api.openai.com/v1:sk-1"),
            (
                "openai/gpt-4o".into(),
                "https://api.openai.com/v1".into(),
                "sk-1".into()
            )
        );
        assert_eq!(
            split_entry("x/y:http://h:8000"),
            ("x/y".into(), "http://h:8000".into(), "".into())
        );
        assert_eq!(split_entry("a/b"), ("a/b".into(), "".into(), "".into()));
    }

    #[test]
    fn set_models_swaps_the_list() {
        let llm = Llm::new(Vec::new(), 0, None);
        assert!(!llm.enabled());
        llm.set_models(parse_models("openai/a::k").unwrap());
        assert!(llm.enabled());
        assert_eq!(llm.pick("zzz").name, "a");
    }

    #[test]
    fn models_parse_from_strings_and_dicts() {
        let m = parse_models("openai/gpt-4o::sk-a,anthropic/claude-x::k2").unwrap();
        assert_eq!(m[0].name, "gpt-4o");
        assert_eq!(m[0].base, "https://api.openai.com/v1");
        assert!(m[1].anthropic() && m[1].key == "k2");
        let j =
            r#"[{"model-name":"c4","params":{"model":"anthropic/claude-sonnet-4","api-key":"k"}}]"#;
        let m = parse_models(j).unwrap();
        assert_eq!(
            (m[0].name.as_str(), m[0].model.as_str()),
            ("c4", "claude-sonnet-4")
        );
        let p = parse_models("*:https://api.anthropic.com/v1:k").unwrap();
        assert!(p[0].anthropic() && p[0].name == "*");
        assert!(parse_models("*:http://a/v1:k,openai/x:::k").is_err());
        assert!(parse_models("nopro/x").is_err());
        assert!(parse_models("").unwrap().is_empty());
    }

    /// An upstream that records the request head+body and answers `{"ok":1}`.
    async fn upstream() -> (u16, tokio::sync::oneshot::Receiver<String>) {
        upstream_reply("{\"ok\":1}\n", "application/json").await
    }

    async fn upstream_reply(
        reply: &'static str,
        ctype: &'static str,
    ) -> (u16, tokio::sync::oneshot::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = vec![0u8; 8192];
            let mut got = 0;
            loop {
                let n = s.read(&mut b[got..]).await.unwrap();
                got += n;
                let t = String::from_utf8_lossy(&b[..got]).into_owned();
                if let Some(i) = t.find("\r\n\r\n") {
                    let len = t
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if got >= i + 4 + len {
                        let _ = tx.send(t);
                        break;
                    }
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
        });
        (port, rx)
    }

    async fn call(llm: Arc<Llm>, req: String) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            llm.serve_conn(s).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out).await;
        out
    }

    fn post(path: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn chat_goes_upstream_with_the_key_and_the_upstream_model() {
        let (port, rx) = upstream().await;
        let models = parse_models(&format!(
            "openai/real-id:http://127.0.0.1:{port}/v1:sk-secret"
        ))
        .unwrap();
        let llm = Llm::new(models, 0, None);
        let out = call(
            llm,
            post(
                "/v1/chat/completions",
                r#"{"model":"real-id","messages":[]}"#,
            ),
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let seen = rx.await.unwrap();
        assert!(seen.starts_with("POST /v1/chat/completions "), "{seen}");
        assert!(
            seen.to_lowercase()
                .contains("authorization: bearer sk-secret")
        );
        assert!(!out.contains("sk-secret"));
    }

    #[tokio::test]
    async fn messages_use_x_api_key() {
        let (port, rx) = upstream().await;
        let models =
            parse_models(&format!("anthropic/claude-x:http://127.0.0.1:{port}/v1:k9")).unwrap();
        let llm = Llm::new(models, 0, None);
        let ok = call(
            llm,
            post("/v1/messages", r#"{"model":"claude-x","max_tokens":1}"#),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        let seen = rx.await.unwrap().to_lowercase();
        assert!(seen.contains("x-api-key: k9") && seen.contains("anthropic-version: 2023-06-01"));
    }

    #[tokio::test]
    async fn openai_request_to_an_anthropic_entry_is_translated() {
        let (port, rx) = upstream_reply(
            r#"{"id":"m1","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2},"content":[{"type":"text","text":"hola"}]}"#,
            "application/json",
        )
        .await;
        let models =
            parse_models(&format!("anthropic/claude-x:http://127.0.0.1:{port}/v1:k9")).unwrap();
        let llm = Llm::new(models, 0, None);
        let out = call(
            llm,
            post(
                "/v1/chat/completions",
                r#"{"model":"claude-x","messages":[{"role":"system","content":"S"},{"role":"user","content":"hi"}]}"#,
            ),
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(
            out.contains("\"chat.completion\"") && out.contains("\"content\":\"hola\""),
            "{out}"
        );
        assert!(out.contains("\"total_tokens\":3"), "{out}");
        let seen = rx.await.unwrap().to_lowercase();
        assert!(seen.starts_with("post /v1/messages "), "{seen}");
        assert!(seen.contains("x-api-key: k9"), "{seen}");
        assert!(
            seen.contains("\"max_tokens\":4096") && seen.contains("\"system\":\"s\""),
            "{seen}"
        );
    }

    #[tokio::test]
    async fn anthropic_request_to_an_openai_entry_streams_translated() {
        let (port, rx) = upstream_reply(
            "data: {\"id\":\"c\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            "text/event-stream",
        )
        .await;
        let models = parse_models(&format!("openai/gpt-x:http://127.0.0.1:{port}/v1:k1")).unwrap();
        let llm = Llm::new(models, 0, None);
        let out = call(
            llm,
            post(
                "/v1/messages",
                r#"{"model":"gpt-x","max_tokens":9,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
        )
        .await;
        assert!(out.contains("event: message_start"), "{out}");
        assert!(out.contains("\"text\":\"Hi\""), "{out}");
        assert!(out.contains("event: message_stop"), "{out}");
        let seen = rx.await.unwrap().to_lowercase();
        assert!(seen.starts_with("post /v1/chat/completions "), "{seen}");
        assert!(seen.contains("authorization: bearer k1"), "{seen}");
        assert!(seen.contains("include_usage"), "{seen}");
    }

    #[tokio::test]
    async fn rpm_limits_an_entry() {
        let (port, _rx) = upstream().await;
        let spec = format!(
            r#"[{{"model_name":"m","litellm_params":{{"model":"openai/m","api_base":"http://127.0.0.1:{port}/v1","rpm":1}}}}]"#
        );
        let llm = Llm::new(parse_models(&spec).unwrap(), 0, None);
        let one = call(
            llm.clone(),
            post("/v1/chat/completions", r#"{"model":"m"}"#),
        )
        .await;
        assert!(one.starts_with("HTTP/1.1 200"), "{one}");
        let two = call(llm, post("/v1/chat/completions", r#"{"model":"m"}"#)).await;
        assert!(two.starts_with("HTTP/1.1 429"), "{two}");
    }

    #[tokio::test]
    async fn models_lists_logical_names() {
        let models = parse_models("openai/a::k,anthropic/b::k").unwrap();
        let llm = Llm::new(models, 0, None);
        let out = call(
            llm,
            "GET /v1/models HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".into(),
        )
        .await;
        assert!(
            out.contains(r#""id":"a""#) && out.contains(r#""id":"b""#),
            "{out}"
        );
    }
}
