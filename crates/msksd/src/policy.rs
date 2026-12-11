//! Runtime HTTP policy, the counterpart of `sbx policy`: allow/deny rules
//! stored in `<state_dir>/policy.json`, managed through the API without a
//! restart, plus a ring buffer with the latest decisions.
//!
//! A rule is the same text the `MSKSD_HTTP_*` variables take
//! (`[METHOD ]host[/path][?query]`); `workspace` scopes it to one workspace.
//! Rules from the environment stay in force next to these.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const LOG_CAP: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub id: u64,
    /// `allow` or `deny`.
    pub action: String,
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub created_at: f64,
}

impl Entry {
    /// The rule in the `ws@rule` form the interceptor parses.
    pub fn raw(&self) -> String {
        match &self.workspace {
            Some(w) => format!("{w}@{}", self.rule),
            None => self.rule.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Decision {
    pub ts: f64,
    pub workspace: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub verdict: String,
    pub rule: String,
}

pub struct PolicyBook {
    file: PathBuf,
    entries: Mutex<Vec<Entry>>,
    log: Mutex<VecDeque<Decision>>,
}

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

impl PolicyBook {
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join("policy.json");
        let entries = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            file,
            entries: Mutex::new(entries),
            log: Mutex::new(VecDeque::new()),
        }
    }

    pub fn list(&self) -> Vec<Entry> {
        self.entries.lock().unwrap().clone()
    }

    pub fn add(
        &self,
        action: &str,
        rule: &str,
        workspace: Option<String>,
    ) -> Result<Entry, String> {
        if action != "allow" && action != "deny" {
            return Err("action must be allow or deny".into());
        }
        let rule = rule.trim();
        if crate::interceptor::HttpRule::parse(rule).is_none() {
            return Err(format!("not a valid rule: {rule:?}"));
        }
        if let Some(w) = &workspace
            && (w.is_empty() || w.contains(['@', ' ', '/', '?']))
        {
            return Err("invalid workspace".into());
        }
        let mut list = self.entries.lock().unwrap();
        if let Some(e) = list
            .iter()
            .find(|e| e.action == action && e.rule == rule && e.workspace == workspace)
        {
            return Ok(e.clone());
        }
        let id = list.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        let e = Entry {
            id,
            action: action.into(),
            rule: rule.into(),
            workspace,
            created_at: now(),
        };
        list.push(e.clone());
        self.save(&list)?;
        Ok(e)
    }

    pub fn remove(&self, id: u64) -> Result<bool, String> {
        let mut list = self.entries.lock().unwrap();
        let before = list.len();
        list.retain(|e| e.id != id);
        if list.len() == before {
            return Ok(false);
        }
        self.save(&list)?;
        Ok(true)
    }

    pub fn clear(&self) -> Result<usize, String> {
        let mut list = self.entries.lock().unwrap();
        let n = list.len();
        list.clear();
        self.save(&list)?;
        Ok(n)
    }

    /// Raw rules of one action, in the `ws@rule` form.
    pub fn raw(&self, action: &str) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.action == action)
            .map(Entry::raw)
            .collect()
    }

    fn save(&self, list: &[Entry]) -> Result<(), String> {
        let tmp = self.file.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, body)
            .and_then(|()| std::fs::rename(&tmp, &self.file))
            .map_err(|e| format!("cannot save {}: {e}", self.file.display()))
    }

    pub fn record(&self, d: Decision) {
        let mut log = self.log.lock().unwrap();
        if log.len() >= LOG_CAP {
            log.pop_front();
        }
        log.push_back(d);
    }

    /// Latest decisions first, optionally for one workspace.
    pub fn recent(&self, workspace: Option<&str>, limit: usize) -> Vec<Decision> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|d| workspace.is_none_or(|w| d.workspace == w))
            .take(limit)
            .cloned()
            .collect()
    }
}

// ---- API ----

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::api::{ApiError, ApiResult, Shared, workspace_or_404};
use crate::auth::Caller;

async fn scope_id(
    st: &std::sync::Arc<crate::api::AppState>,
    caller: Caller,
    reference: Option<String>,
) -> ApiResult<Option<String>> {
    match reference.filter(|r| !r.is_empty()) {
        None => Ok(None),
        Some(r) => Ok(Some(workspace_or_404(st, r, caller.viewer()).await?.id)),
    }
}

pub async fn list(State(st): Shared, _caller: Caller) -> Json<Value> {
    Json(json!({"rules": st.interceptor.policy().list()}))
}

#[derive(Deserialize)]
pub struct NewRule {
    action: String,
    rule: String,
    #[serde(default)]
    workspace: Option<String>,
}

pub async fn add(
    State(st): Shared,
    caller: Caller,
    Json(body): Json<NewRule>,
) -> ApiResult<Json<Entry>> {
    caller.operator_only()?;
    let ws = scope_id(&st, caller, body.workspace).await?;
    let e = st
        .interceptor
        .policy()
        .add(&body.action, &body.rule, ws)
        .map_err(|m| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, m))?;
    st.interceptor.apply_rules();
    Ok(Json(e))
}

pub async fn remove(
    State(st): Shared,
    caller: Caller,
    UrlPath(id): UrlPath<u64>,
) -> ApiResult<Json<Value>> {
    caller.operator_only()?;
    let gone = st
        .interceptor
        .policy()
        .remove(id)
        .map_err(ApiError::internal)?;
    if !gone {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such rule"));
    }
    st.interceptor.apply_rules();
    Ok(Json(json!({"removed": id})))
}

pub async fn reset(State(st): Shared, caller: Caller) -> ApiResult<Json<Value>> {
    caller.operator_only()?;
    let n = st.interceptor.policy().clear().map_err(ApiError::internal)?;
    st.interceptor.apply_rules();
    Ok(Json(json!({"removed": n})))
}

#[derive(Deserialize)]
pub struct CheckReq {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    method: Option<String>,
    host: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    query: Option<String>,
}

pub async fn check(
    State(st): Shared,
    caller: Caller,
    Json(b): Json<CheckReq>,
) -> ApiResult<Json<Value>> {
    let ws = scope_id(&st, caller, b.workspace).await?.unwrap_or_default();
    let method = b.method.unwrap_or_else(|| "GET".into()).to_ascii_uppercase();
    let (allow, reason) = st.interceptor.check(
        &ws,
        &method,
        &b.host,
        b.path.as_deref().unwrap_or("/"),
        b.query.as_deref().unwrap_or(""),
    );
    Ok(Json(json!({
        "verdict": if allow { "allow" } else { "deny" },
        "rule": reason,
    })))
}

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

pub async fn log(
    State(st): Shared,
    caller: Caller,
    Query(q): Query<LogQuery>,
) -> ApiResult<Json<Value>> {
    let ws = scope_id(&st, caller, q.workspace).await?;
    let rows = st
        .interceptor
        .policy()
        .recent(ws.as_deref(), q.limit.unwrap_or(100).min(LOG_CAP));
    Ok(Json(json!({"decisions": rows})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("msks-policy-{}-{}", std::process::id(), now()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rules_persist_and_dedupe() {
        let d = tmp();
        let b = PolicyBook::load(&d);
        let a = b.add("deny", "evil.example", None).unwrap();
        assert_eq!(b.add("deny", "evil.example", None).unwrap().id, a.id);
        let w = b.add("allow", "GET api.example/v1/*", Some("abc".into())).unwrap();
        assert_eq!(w.raw(), "abc@GET api.example/v1/*");
        let again = PolicyBook::load(&d);
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.raw("deny"), vec!["evil.example".to_string()]);
        assert!(again.remove(a.id).unwrap());
        assert!(!again.remove(a.id).unwrap());
        assert_eq!(PolicyBook::load(&d).list().len(), 1);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn bad_input_is_refused() {
        let d = tmp();
        let b = PolicyBook::load(&d);
        assert!(b.add("maybe", "x.example", None).is_err());
        assert!(b.add("deny", "", None).is_err());
        assert!(b.add("deny", "x.example", Some("a b".into())).is_err());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn log_is_bounded_and_newest_first() {
        let d = tmp();
        let b = PolicyBook::load(&d);
        for i in 0..(LOG_CAP + 10) {
            b.record(Decision {
                ts: i as f64,
                workspace: if i % 2 == 0 { "a" } else { "b" }.into(),
                host: "h".into(),
                port: 443,
                method: "GET".into(),
                path: "/".into(),
                verdict: "allow".into(),
                rule: "default".into(),
            });
        }
        let r = b.recent(None, 1000);
        assert_eq!(r.len(), LOG_CAP);
        assert_eq!(r[0].ts, (LOG_CAP + 9) as f64);
        assert!(b.recent(Some("a"), 5).iter().all(|d| d.workspace == "a"));
        std::fs::remove_dir_all(d).ok();
    }
}
