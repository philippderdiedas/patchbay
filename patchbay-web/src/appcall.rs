// SPDX-License-Identifier: GPL-3.0-or-later
//! Call API of the apps that place calls (docs/configuration.md, Apps): voice service apps start
//! calls with their token (`POST /api/v1/apps/<id>/calls`) and read who is on a call
//! (`GET …/calls/<uuid>`). The checks here (token, kind, persons list, emergency numbers) are the
//! first line; the dialplan checks again with the same data (view app_caller: app-call-int,
//! app-call-out → sub-outbound). Settings and tokens are managed on the app page (apps.rs).

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::{AppState, apps::check_audiosocket_target, db};

/// "8-4-4-4-12" hex digits: the service's correlation id, which goes into the Dial string and comes
/// back as the first AudioSocket frame
pub fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

pub fn sha256_hex(s: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(s.as_bytes()))
}

/// API calls per app and minute (a service gone wild must not ring everybody's phones in a loop)
const API_CALLS_PER_MINUTE: usize = 20;
static API_CALLS: std::sync::Mutex<Option<std::collections::HashMap<i32, Vec<std::time::Instant>>>> = std::sync::Mutex::new(None);

fn api_rate_ok(app_id: i32) -> bool {
    let now = std::time::Instant::now();
    let mut g = API_CALLS.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    let v = m.entry(app_id).or_default();
    v.retain(|t| now.duration_since(*t) < std::time::Duration::from_secs(60));
    if v.len() >= API_CALLS_PER_MINUTE {
        return false;
    }
    v.push(now);
    true
}

#[derive(Deserialize)]
pub struct ApiCall {
    to: String,
    uuid: String,
}

fn api_error(status: axum::http::StatusCode, msg: &str) -> Response {
    (status, axum::Json(serde_json::json!({"error": msg}))).into_response()
}

/// POST /api/v1/apps/{id}/calls with `Authorization: Bearer <token>` and {"to": "1000", "uuid": …}:
/// a person: rings their devices (Local/<extension>@group-member, no forwards or voicemail; not
/// when the person has DND on); another internal number of a ticked kind: api_internal; a phone
/// number with dialling classes: api_external. Up to 30 s with the app as caller; when answered,
/// the call goes to the app's AudioSocket service with that UUID (context app-call). The service
/// needs no AMI/ARI access. 202 {"uuid": …} once
/// Asterisk took the call (Async Originate: whether it is answered, the service learns from the
/// AudioSocket connection).
/// The app behind a call API request: its bearer token, for an active voice service app with this
/// id. (number, name, config) or the error answer.
async fn api_app(app: &AppState, id: i32, headers: &axum::http::HeaderMap) -> Result<(i16, String, serde_json::Value), Response> {
    use axum::http::StatusCode;
    let auth = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    let token = match auth.split_once(' ') {
        Some((scheme, t)) if scheme.eq_ignore_ascii_case("bearer") => t.trim(),
        _ => "",
    };
    if token.is_empty() {
        return Err(api_error(StatusCode::UNAUTHORIZED, "token missing"));
    }
    let row: Result<Option<(i16, String, serde_json::Value)>, _> = sqlx::query_as(
        "SELECT a.number, a.name, a.config FROM app_api_tokens t JOIN apps a ON a.id = t.app_id
         WHERE t.app_id = $1 AND t.token_sha256 = $2 AND a.kind = 'audiosocket' AND a.owner_user_id IS NULL
           AND a.enabled AND a.deleted_at IS NULL",
    )
    .bind(id)
    .bind(sha256_hex(token))
    .fetch_optional(&app.db)
    .await;
    match row {
        Ok(Some(r)) => Ok(r),
        Ok(None) => {
            tracing::warn!("app call API: wrong token or app {id} not active");
            Err(api_error(StatusCode::UNAUTHORIZED, "wrong token, or the app is not active"))
        }
        Err(e) => {
            tracing::warn!("app call API: {e:#}");
            Err(api_error(StatusCode::SERVICE_UNAVAILABLE, "database"))
        }
    }
}

pub async fn api_call(State(app): State<AppState>, Path(id): Path<i32>, headers: axum::http::HeaderMap, body: axum::body::Bytes) -> Response {
    use axum::http::StatusCode;
    let (number, name, config) = match api_app(&app, id, &headers).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Ok(f) = serde_json::from_slice::<ApiCall>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "body: {\"to\": \"<extension>\", \"uuid\": \"<uuid>\"}");
    };
    let to = f.to.trim();
    let uuid = f.uuid.trim().to_ascii_lowercase();
    if !valid_uuid(&uuid) {
        return api_error(StatusCode::BAD_REQUEST, "uuid: 8-4-4-4-12 hex digits");
    }
    let s = |k: &str| config.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let Ok(target) = check_audiosocket_target(&s("target")) else {
        return api_error(StatusCode::CONFLICT, "the app has no valid service address");
    };
    let codec = if s("codec") == "slin" { "slin" } else { "slin16" };
    let clean_name: String = name.chars().filter(|c| !matches!(c, '"' | '\r' | '\n' | ',' | '<' | '>' | '\\')).collect();
    let callerid = format!("\"{clean_name}\" <{number}>");
    if uuid_taken(&uuid, id) {
        return api_error(StatusCode::CONFLICT, "uuid already used by another call");
    }
    let internal = to.len() == 4 && to.chars().all(|c| c.is_ascii_digit()) && !to.starts_with('0');
    if !internal {
        return api_external(&app, id, number, &config, to, &uuid, &target, codec, &callerid).await;
    }
    // 4 digits: what the number is (number registry) and whether the app may reach that kind
    let kinds: Vec<String> = config.get("kinds").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let nk: Result<Option<String>, _> = sqlx::query_scalar("SELECT kind FROM numbers WHERE number::text = $1").bind(to).fetch_optional(&app.db).await;
    let nk = match nk {
        Ok(Some(k)) => k,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "no such internal number"),
        Err(e) => {
            tracing::warn!("app call API: {e:#}");
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "database");
        }
    };
    // number registry kind → allowed kind: the same mapping as sub-internal (KR) and app-call-int in
    // extensions.conf and the view app_caller (kinds person, group, ivr, app) – keep them in sync
    let kind = match nk.as_str() {
        "person" => "person",
        "group" => "group",
        "ivr" => "ivr",
        "app" | "company_app" | "custom_app" => "app",
        _ => "",
    };
    if kind.is_empty() || !kinds.iter().any(|k| k == kind) {
        return api_error(StatusCode::FORBIDDEN, "this app may not call that kind of number");
    }
    if kind != "person" {
        return api_internal(&app, id, number, to, &nk, &uuid, &target, codec, &callerid).await;
    }
    // an active person with phone permission (as a call to the extension would need)
    let person: Result<Option<(i32, bool)>, _> =
        sqlx::query_as("SELECT id, dnd FROM users WHERE extension::text = $1 AND enabled AND phone_allowed AND deleted_at IS NULL")
            .bind(to)
            .fetch_optional(&app.db)
            .await;
    let (uid, dnd) = match person {
        Ok(Some(p)) => p,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "no active person with that extension"),
        Err(e) => {
            tracing::warn!("app call API: {e:#}");
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "database");
        }
    };
    // the app's list holds person ids (an extension given to somebody else later does not count)
    let listed: Vec<i64> = config.get("target_users").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_i64()).collect()).unwrap_or_default();
    if !s("targets").is_empty() && !listed.contains(&(uid as i64)) {
        return api_error(StatusCode::FORBIDDEN, "this app may not call that person");
    }
    if dnd {
        return api_error(StatusCode::CONFLICT, "the person has do not disturb on");
    }
    if !api_rate_ok(id) {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "too many calls, at most 20 per minute");
    }
    let channel = format!("Local/{to}@group-member");
    let vars = [("PBX_APP_TARGET", target.as_str()), ("PBX_APP_UUID", uuid.as_str()), ("PBX_APP_AUDIO", codec)];
    if let Err(e) = crate::ami::originate(&channel, "app-call", "s", &callerid, &vars).await {
        tracing::warn!("app call API: app {number} → {to}: {e:#}");
        return api_error(StatusCode::BAD_GATEWAY, "Asterisk did not accept the call");
    }
    let _ = sqlx::query("UPDATE app_api_tokens SET last_used_at = now() WHERE app_id = $1").bind(id).execute(&app.db).await;
    let _ = db::audit(&app.db, &format!("app:{number}"), "app.api_call", &format!("user:{to}"), serde_json::json!({"uuid": uuid})).await;
    remember_call(&uuid, CallInfo::outbound(id, to));
    (StatusCode::ACCEPTED, axum::Json(serde_json::json!({"uuid": uuid}))).into_response()
}

/// Call group, IVR or app from the call API: Local/<number>@app-call-int through sub-internal with
/// the app's kinds; never a dial-through (its permissions are not this app's).
#[allow(clippy::too_many_arguments)]
async fn api_internal(app: &AppState, id: i32, number: i16, to: &str, nk: &str, uuid: &str, target: &str, codec: &str, callerid: &str) -> Response {
    use axum::http::StatusCode;
    if nk == "company_app" || nk == "app" {
        let gw: Result<bool, _> = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE number::text = $1 AND kind = 'gateway' AND deleted_at IS NULL)")
            .bind(to)
            .fetch_one(&app.db)
            .await;
        match gw {
            Ok(false) => {}
            Ok(true) => return api_error(StatusCode::FORBIDDEN, "a dial-through cannot be called by an app"),
            Err(e) => {
                tracing::warn!("app call API: {e:#}");
                return api_error(StatusCode::SERVICE_UNAVAILABLE, "database");
            }
        }
    }
    if !api_rate_ok(id) {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "too many calls, at most 20 per minute");
    }
    let id_s = id.to_string();
    let channel = format!("Local/{to}@app-call-int");
    let vars = [("PBX_APP_ID", id_s.as_str()), ("PBX_APP_TARGET", target), ("PBX_APP_UUID", uuid), ("PBX_APP_AUDIO", codec)];
    if let Err(e) = crate::ami::originate(&channel, "app-call", "s", callerid, &vars).await {
        tracing::warn!("app call API: app {number} → {to}: {e:#}");
        return api_error(StatusCode::BAD_GATEWAY, "Asterisk did not accept the call");
    }
    let _ = sqlx::query("UPDATE app_api_tokens SET last_used_at = now() WHERE app_id = $1").bind(id).execute(&app.db).await;
    let _ = db::audit(&app.db, &format!("app:{number}"), "app.api_call", &format!("number:{to}"), serde_json::json!({"uuid": uuid})).await;
    remember_call(uuid, CallInfo::outbound(id, to));
    (StatusCode::ACCEPTED, axum::Json(serde_json::json!({"uuid": uuid}))).into_response()
}

/// External number from the call API: only with dialling classes on the app, never an emergency
/// number; the daily limit is counted in sub-outbound (like a dial-through's). Local/<number>@app-call-out goes through sub-outbound
/// with the app's classes and caller ID (dial rules, trunks, channel limits as for a person).
#[allow(clippy::too_many_arguments)]
async fn api_external(app: &AppState, id: i32, number: i16, config: &serde_json::Value, to: &str, uuid: &str, target: &str, codec: &str, callerid: &str) -> Response {
    use axum::http::StatusCode;
    let digits = to.strip_prefix('+').unwrap_or(to);
    if digits.len() < 3 || digits.len() > 20 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return api_error(StatusCode::BAD_REQUEST, "to: an internal number (4 digits) or a phone number (digits, optionally +)");
    }
    let classes = config.get("classes").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    if classes == 0 {
        return api_error(StatusCode::FORBIDDEN, "this app may not call external numbers (no dialling classes)");
    }
    // emergency numbers never, in any form sub-outbound turns into one (0112, +49112, 0049112 …):
    // the same normalisation as the dialplan
    let n = crate::admin::normalise_with(to, &app.cfg.country_code, &app.cfg.emergency_numbers);
    if app.cfg.emergency_numbers.contains(&n) {
        return api_error(StatusCode::FORBIDDEN, "emergency numbers cannot be called by an app");
    }
    if !api_rate_ok(id) {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "too many calls, at most 20 per minute");
    }
    let id_s = id.to_string();
    let channel = format!("Local/{to}@app-call-out");
    let vars = [("PBX_APP_CALLER", id_s.as_str()), ("PBX_APP_TARGET", target), ("PBX_APP_UUID", uuid), ("PBX_APP_AUDIO", codec)];
    if let Err(e) = crate::ami::originate(&channel, "app-call", "s", callerid, &vars).await {
        tracing::warn!("app call API: app {number} → {to}: {e:#}");
        return api_error(StatusCode::BAD_GATEWAY, "Asterisk did not accept the call");
    }
    let _ = sqlx::query("UPDATE app_api_tokens SET last_used_at = now() WHERE app_id = $1").bind(id).execute(&app.db).await;
    let _ = db::audit(&app.db, &format!("app:{number}"), "app.api_call_out", &format!("number:{to}"), serde_json::json!({"uuid": uuid})).await;
    remember_call(uuid, CallInfo::outbound(id, to));
    (StatusCode::ACCEPTED, axum::Json(serde_json::json!({"uuid": uuid}))).into_response()
}

// --- Call info per UUID (GET /api/v1/apps/{id}/calls/{uuid}) -------------------------------------

/// What the service may learn about one of its calls. Kept in memory for CALL_INFO_TTL: the
/// service asks right after the AudioSocket connection; after a restart of patchbay-web the
/// running calls are unknown (404), which the service treats like an unverified caller.
#[derive(Clone)]
struct CallInfo {
    app_id: i32,
    /// "in" (call to the app's number) or "out" (started through the API)
    direction: &'static str,
    /// in: the caller as it came (a person's extension when verified); out: the number called
    party: String,
    name: String,
    /// in: own number (E.164) the call came in on, empty for internal calls
    did: String,
    /// in: the caller is an own signed-in device (party = its person's extension)
    verified: bool,
    at: std::time::Instant,
}

impl CallInfo {
    fn outbound(app_id: i32, to: &str) -> Self {
        CallInfo { app_id, direction: "out", party: to.to_string(), name: String::new(), did: String::new(), verified: false, at: std::time::Instant::now() }
    }
}

const CALL_INFO_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const CALL_INFO_MAX: usize = 5000;
static CALL_INFO: std::sync::Mutex<Option<std::collections::HashMap<String, CallInfo>>> = std::sync::Mutex::new(None);

fn remember_call(uuid: &str, info: CallInfo) {
    let mut g = CALL_INFO.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    m.retain(|_, c| c.at.elapsed() < CALL_INFO_TTL);
    if m.len() >= CALL_INFO_MAX {
        // a flood of calls: drop the oldest
        if let Some(k) = m.iter().min_by_key(|(_, c)| c.at).map(|(k, _)| k.clone()) {
            m.remove(&k);
        }
    }
    m.insert(uuid.to_string(), info);
}

/// The UUID belongs to a call of another app (a service must not overwrite another's call info)
fn uuid_taken(uuid: &str, app_id: i32) -> bool {
    recall(uuid).is_some_and(|c| c.app_id != app_id)
}

fn recall(uuid: &str) -> Option<CallInfo> {
    let g = CALL_INFO.lock().unwrap();
    g.as_ref()?.get(uuid).filter(|c| c.at.elapsed() < CALL_INFO_TTL).cloned()
}

/// Caller ID text from the dialplan: printable, at most `max` characters
fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

#[derive(Deserialize)]
pub struct InboundCall {
    id: i32,
    uuid: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    did: String,
    #[serde(default)]
    verified: String,
}

/// POST /internal/app/inbound (dialplan, exten audiosocket in sub-app): a call to a voice service
/// app is about to be connected with this UUID.
pub async fn internal_inbound(axum::Form(f): axum::Form<InboundCall>) -> &'static str {
    let uuid = f.uuid.trim().to_ascii_lowercase();
    if !valid_uuid(&uuid) {
        return "err";
    }
    let name = clean(&f.name, 80);
    let from = clean(&f.from, 40);
    remember_call(
        &uuid,
        CallInfo {
            app_id: f.id,
            direction: "in",
            name: if name == from { String::new() } else { name },
            party: from,
            did: clean(&f.did, 20),
            verified: f.verified == "1",
            at: std::time::Instant::now(),
        },
    );
    "ok"
}

/// GET /api/v1/apps/{id}/calls/{uuid} with the app's token: who is on this call. Incoming:
/// {"uuid", "direction": "in", "from", "from_e164", "name", "did", "verified"}; "verified" only
/// for an own signed-in device ("from" is then the person's extension), an external caller ID is
/// never proof. Calls started through the API: {"uuid", "direction": "out", "to"}. 404 unknown
/// (another app's call, older than 15 minutes, or patchbay-web restarted meanwhile).
pub async fn api_call_info(State(app): State<AppState>, Path((id, uuid)): Path<(i32, String)>, headers: axum::http::HeaderMap) -> Response {
    use axum::http::StatusCode;
    if let Err(resp) = api_app(&app, id, &headers).await {
        return resp;
    }
    let uuid = uuid.trim().to_ascii_lowercase();
    let Some(c) = recall(&uuid).filter(|c| c.app_id == id) else {
        return api_error(StatusCode::NOT_FOUND, "unknown call");
    };
    let body = if c.direction == "out" {
        serde_json::json!({"uuid": uuid, "direction": "out", "to": c.party})
    } else {
        let e164 = if c.verified { None } else { crate::admin::to_e164_with(&c.party, &app.cfg.country_code) };
        serde_json::json!({
            "uuid": uuid, "direction": "in", "from": c.party, "from_e164": e164,
            "name": c.name, "did": c.did, "verified": c.verified,
        })
    };
    (StatusCode::OK, axum::Json(body)).into_response()
}

/// The app call API (no browser, no session: authenticated by the app's token).
pub fn api_router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/apps/{id}/calls", axum::routing::post(api_call).layer(axum::extract::DefaultBodyLimit::max(4096)))
        .route("/api/v1/apps/{id}/calls/{uuid}", axum::routing::get(api_call_info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids() {
        assert!(valid_uuid("3f2b6a1c-9d4e-4f6a-8b2c-1a2b3c4d5e6f"));
        assert!(valid_uuid("3F2B6A1C-9D4E-4F6A-8B2C-1A2B3C4D5E6F"));
        for bad in ["", "3f2b6a1c9d4e4f6a8b2c1a2b3c4d5e6f", "3f2b6a1c-9d4e-4f6a-8b2c-1a2b3c4d5e6", "3f2b6a1c-9d4e-4f6a-8b2c-1a2b3c4d5e6g", "3f2b6a1c-9d4e-4f6a-8b2c/1a2b3c4d5e6f", "3f2b6a1c-9d4e-4f6a-8b2c-1a2b3c4d5e6f)"] {
            assert!(!valid_uuid(bad), "{bad}");
        }
    }

    #[test]
    fn call_info() {
        let u = "3f2b6a1c-9d4e-4f6a-8b2c-1a2b3c4d5e6f";
        remember_call(u, CallInfo::outbound(3, "1000"));
        assert_eq!(recall(u).map(|c| (c.app_id, c.party)), Some((3, "1000".to_string())));
        assert!(recall("00000000-0000-0000-0000-000000000000").is_none());
        assert_eq!(clean("a\r\nb", 80), "ab");
    }

    #[test]
    fn rate_limit() {
        for _ in 0..API_CALLS_PER_MINUTE {
            assert!(api_rate_ok(-7));
        }
        assert!(!api_rate_ok(-7));
        assert!(api_rate_ok(-8));
    }
}
