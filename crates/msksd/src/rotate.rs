//! Tokens that come back in an answer. An OAuth refresh, a key-creation call
//! or similar returns real credentials; the guest must never hold them. The
//! interceptor hands each one to [`upsert`], which stores the value (age
//! blobs for the workspace's key, plaintext only in the daemon's memory) as a
//! placeholder scoped to that workspace and host, and the answer carries the
//! placeholder instead. The same field of the same secret keeps one
//! placeholder: a later rotation changes the value behind it, not what the
//! guest holds. No operator session is needed (encrypting needs only keys).

use msks_store::Store;
use msks_store::secrets::{PlaceholderIn, SENTINEL_PREFIX, backend_ref, new_sentinel};
use serde_json::Value;

use crate::secrets::SecretState;

/// JSON keys whose string value is a credential. `id_token` is left alone:
/// a JWT of identity that agents decode locally.
pub const TOKEN_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "api_key",
    "apikey",
    "token",
    "session_token",
    "client_secret",
    "accessToken",
    "refreshToken",
    "apiKey",
];

/// Paths of calls that hand out credentials.
pub fn path_hint(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    ["oauth", "token", "auth", "key", "login", "session", "credential"]
        .iter()
        .any(|h| p.contains(h))
}

const MIN_LEN: usize = 16;

/// Walk `v`; every credential field holding a plain string goes through
/// `swap` (field name, value) and is replaced by what it returns. Returns how
/// many fields changed, or the first error.
pub fn walk(
    v: &mut Value,
    swap: &mut dyn FnMut(&str, &str) -> Result<String, String>,
) -> Result<usize, String> {
    let mut n = 0;
    match v {
        Value::Object(m) => {
            for (k, val) in m.iter_mut() {
                if TOKEN_KEYS.contains(&k.as_str())
                    && let Value::String(s) = val
                {
                    if s.len() >= MIN_LEN && !s.starts_with(SENTINEL_PREFIX) && !s.starts_with("mskssec2_") {
                        *s = swap(k, s)?;
                        n += 1;
                    }
                } else {
                    n += walk(val, swap)?;
                }
            }
        }
        Value::Array(a) => {
            for x in a {
                n += walk(x, swap)?;
            }
        }
        _ => {}
    }
    Ok(n)
}

/// The placeholder for `field` of `parent` in workspace `ws`, holding
/// `value` from now on; its sentinel. Created on first use, re-encrypted
/// afterwards.
#[allow(clippy::too_many_arguments)]
pub fn upsert(
    store: &Store,
    sec: &SecretState,
    owner: u32,
    ws: &str,
    parent: &str,
    field: &str,
    host: &str,
    value: &str,
) -> Result<String, String> {
    let name = format!("{parent}__{field}");
    if !msks_store::secrets::valid_name(&name) || name.len() > 128 {
        return Err(format!("{name} is not a usable placeholder name"));
    }
    let cov = vec![ws.to_string()];
    let e = |x: &dyn std::fmt::Display| x.to_string();
    let existing = store.placeholder_for(&cov, &name, Some(owner)).map_err(|x| e(&x))?;
    let (row, fresh) = match existing {
        Some(r) => (r, false),
        None => (
            store
                .create_placeholder(&PlaceholderIn {
                    owner_uid: Some(owner),
                    workspaces: &cov,
                    name: &name,
                    sentinel: &new_sentinel(false),
                    dests: &[host.to_string()],
                    backend_ref: &backend_ref(owner, &cov, &name),
                    expires_at: None,
                })
                .map_err(|x| e(&x))?,
            true,
        ),
    };
    let id = row["id"].as_i64().unwrap_or(0);
    let r = row["backend_ref"].as_str().unwrap_or("").to_string();
    let sentinel = row["sentinel"].as_str().unwrap_or("").to_string();
    let undo = |store: &Store| {
        if fresh {
            let _ = store.delete_placeholder(id);
        }
    };
    let recipients = match store.secret_recipient_keys(&cov, Some(owner)) {
        Ok(r) => r,
        Err(x) => {
            undo(store);
            return Err(e(&x));
        }
    };
    if !recipients.contains_key(ws) {
        undo(store);
        return Err(format!("workspace {ws} carries no ssh public key to encrypt the secret to"));
    }
    let blobs = match crate::secrets::blob_recipients(value.as_bytes(), &recipients) {
        Ok(b) => b,
        Err(x) => {
            undo(store);
            return Err(format!("{}: {}", x.0, x.1));
        }
    };
    if let Err(x) = store.write_secret_blobs(id, &blobs) {
        undo(store);
        return Err(e(&x));
    }
    sec.plain.store([(r, value.to_string())]);
    Ok(sentinel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_fields_are_found_anywhere_and_sentinels_skipped() {
        let mut v = json!({
            "access_token": "AAAAAAAAAAAAAAAAAAAA",
            "refresh_token": "mskssec1_alreadyaplaceholder",
            "expires_in": 3600,
            "id_token": "eyJhbGciOiJ-not-touched-by-us",
            "data": [{"api_key": "sk-0123456789abcdefgh"}, {"token": "short"}],
        });
        let mut seen = vec![];
        let n = walk(&mut v, &mut |k, val| {
            seen.push((k.to_string(), val.to_string()));
            Ok(format!("PH_{k}"))
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(v["access_token"], "PH_access_token");
        assert_eq!(v["data"][0]["api_key"], "PH_api_key");
        assert_eq!(v["refresh_token"], "mskssec1_alreadyaplaceholder");
        assert_eq!(v["id_token"], "eyJhbGciOiJ-not-touched-by-us");
        assert_eq!(v["data"][1]["token"], "short");
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn an_error_stops_the_walk() {
        let mut v = json!({"access_token": "AAAAAAAAAAAAAAAAAAAA"});
        assert!(walk(&mut v, &mut |_, _| Err("no".into())).is_err());
    }

    #[test]
    fn path_hints() {
        assert!(path_hint("/v1/oauth/token") && path_hint("/api/keys") && !path_hint("/v1/messages"));
    }
}
