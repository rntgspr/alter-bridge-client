//! Authenticated Kimi Agent Protocol discovery and metadata-only prompt submission.

use std::path::{Path, PathBuf};
use std::time::Duration;

use alter_bridge_protocol::Author;
use serde::Deserialize;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
struct Instance {
    pid: u32,
    host: String,
    port: u16,
    #[serde(default)]
    product: String,
    #[serde(default)]
    started_at: i64,
}

struct Service {
    origin: String,
    token: String,
    agent: ureq::Agent,
}

/// Returns Kimi's data root, honoring its native override.
fn root(home: &Path) -> PathBuf {
    std::env::var_os("KIMI_CODE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".kimi-code"))
}

/// Reads the shared local KAP bearer token without exposing it in errors or logs.
fn token(root: &Path) -> Result<String, String> {
    let bytes = std::fs::read(root.join("server.token"))
        .map_err(|_| "Kimi KAP credentials are unreadable".to_string())?;
    let token = String::from_utf8(bytes)
        .map_err(|_| "Kimi KAP credentials are invalid".to_string())?
        .trim()
        .to_owned();
    if token.is_empty() || token.len() > 4096 {
        return Err("Kimi KAP credentials are invalid".into());
    }

    Ok(token)
}

/// Returns live instance candidates with Desktop first, then newest start time.
fn instances(root: &Path) -> Vec<Instance> {
    let mut instances: Vec<Instance> = std::fs::read_dir(root.join("server/instances"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|instance: &Instance| {
            instance.port > 0
                && i32::try_from(instance.pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
        })
        .collect();
    instances.sort_by_key(|instance| {
        (
            instance.product != "kimi-code-desktop",
            -instance.started_at,
        )
    });

    instances
}

/// Maps an instance's bind host to an explicitly authenticated loopback origin.
fn origin(instance: &Instance) -> Option<String> {
    let host = match instance.host.as_str() {
        "0.0.0.0" | "127.0.0.1" | "localhost" => "127.0.0.1".to_owned(),
        "::" | "::1" => "[::1]".to_owned(),
        _ => return None,
    };

    Some(format!("http://{host}:{}", instance.port))
}

/// Sends one bounded authenticated request and returns its successful KAP data envelope.
fn call(
    service: &Service,
    method: &str,
    route: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let url = format!("{}{route}", service.origin);
    let result = match (method, body) {
        ("GET", None) => service
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", service.token))
            .call(),
        ("PUT", Some(body)) => service
            .agent
            .put(&url)
            .header("Authorization", &format!("Bearer {}", service.token))
            .send_json(body),
        _ => return Err("unsupported Kimi KAP request".into()),
    };
    let mut response = result.map_err(|_| format!("Kimi KAP {method} {route} failed"))?;
    if !(200..300).contains(&response.status().as_u16()) {
        return Err(format!(
            "Kimi KAP {method} {route} refused ({})",
            response.status().as_u16()
        ));
    }
    let value: Value = response
        .body_mut()
        .with_config()
        .limit(RESPONSE_LIMIT)
        .read_json()
        .map_err(|_| format!("Kimi KAP {method} {route} returned invalid JSON"))?;
    if value.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(format!("Kimi KAP {method} {route} was not accepted"));
    }

    value
        .get("data")
        .cloned()
        .ok_or_else(|| format!("Kimi KAP {method} {route} returned no data"))
}

/// Attaches to the first live authenticated loopback KAP server without starting one.
fn service(home: &Path) -> Result<Service, String> {
    let root = root(home);
    let token = token(&root)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();

    for instance in instances(&root) {
        let Some(origin) = origin(&instance) else {
            continue;
        };
        let service = Service {
            origin,
            token: token.clone(),
            agent: agent.clone(),
        };
        let url = format!("{}/api/v1/kap.md", service.origin);
        if service
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", service.token))
            .call()
            .is_ok_and(|response| response.status().as_u16() == 200)
        {
            return Ok(service);
        }
    }

    Err("Kimi KAP has no authenticated loopback server".into())
}

/// Lists unarchived sessions available through a running KAP server.
pub(crate) fn active(home: &Path) -> Result<Vec<Author>, String> {
    let service = service(home)?;
    let data = call(
        &service,
        "GET",
        "/api/v1/sessions?page_size=100&archived=false&sort=updated_at_desc",
        None,
    )?;
    let sessions = data
        .get("items")
        .and_then(Value::as_array)
        .ok_or("Kimi KAP session list has an unexpected shape")?;

    Ok(sessions
        .iter()
        .filter_map(|session| {
            let id = session.get("id")?.as_str()?;
            if !crate::session::is_full_id(crate::session::Provider::Kimi, id) {
                return None;
            }
            Some(Author {
                id: id.to_owned(),
                name: session
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect())
}

/// Reports whether one exact session is available through KAP.
pub(crate) fn contains(home: &Path, id: &str) -> Result<bool, String> {
    if !crate::session::is_full_id(crate::session::Provider::Kimi, id) {
        return Ok(false);
    }
    let service = service(home)?;
    let session = call(&service, "GET", &format!("/api/v1/sessions/{id}"), None)?;

    Ok(session.get("id").and_then(Value::as_str) == Some(id)
        && session.get("archived").and_then(Value::as_bool) != Some(true))
}

/// Queues one metadata-only prompt and requires KAP to confirm queue acceptance.
pub(crate) fn notify(
    home: &Path,
    id: &str,
    notification_id: &str,
    text: &str,
) -> Result<(), String> {
    if !crate::session::is_full_id(crate::session::Provider::Kimi, id) {
        return Err("recipient is not a Kimi session ID".into());
    }
    let service = service(home)?;
    let data = call(
        &service,
        "PUT",
        &format!("/api/v1/sessions/{id}/prompts/{notification_id}"),
        Some(json!({
            "content": [{"type": "text", "text": text}],
            "delivery": "queue"
        })),
    )?;
    if data.get("accepted_as").and_then(Value::as_str) != Some("queue") {
        return Err("Kimi KAP did not confirm the queued notice".into());
    }

    Ok(())
}
