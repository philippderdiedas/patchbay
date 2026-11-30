// SPDX-License-Identifier: GPL-3.0-or-later
//! Self-service apps (docs/architecture.md, apps): conference, music, announcement, echo, alias,
//! plus the user's own media uploads used by them.

use std::path::PathBuf;

use askama::Template;
use axum::{
    extract::{Multipart, Path, State},
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::Form as MultiForm;
use serde::Deserialize;
use sqlx::{FromRow, PgPool};

use crate::{AppError, AppState, auth::CurrentUser, db, sounds, ui::{Ctx, render}};

pub const KINDS: &[&str] = &["conference", "music", "announcement", "echo", "alias", "clock", "group", "script", "gateway", "audiosocket"];

/// Kinds only admins create (organization apps), never personal apps, not even via PBX_USER_APPS:
/// a dial-through bypasses the caller's route permissions; an AudioSocket app sends calls to an
/// external service and may start calls through the API.
pub const COMPANY_ONLY_KINDS: &[&str] = &["gateway", "audiosocket"];

/// Kinds users get with PBX_USER_APPS=on. A new kind that can reach outside (scripts) is not
/// added here: it has to be listed in PBX_USER_APPS explicitly.
pub const USER_SAFE_KINDS: &[&str] = &["conference", "music", "announcement", "echo", "alias", "clock", "group"];

/// Kinds users may create at this site (PBX_USER_APPS), in the order of KINDS.
pub fn user_kinds(cfg: &crate::config::Config) -> Vec<&'static str> {
    KINDS.iter().copied().filter(|k| cfg.user_app_kinds.iter().any(|u| u == k)).collect()
}

/// English label of an app kind (incl. "custom" for admin dialplan apps), translated in the UI.
/// Used everywhere an app kind is shown: app lists and pages, the help page, CardDAV services.
pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "conference" => "Conference room",
        "music" => "Hold music",
        "announcement" => "Announcement",
        "echo" => "Echo test",
        "alias" => "Alias",
        "clock" => "Speaking clock",
        "group" => "Call group",
        "script" => "Script",
        "gateway" => "Dial-through",
        "audiosocket" => "Voice service (AudioSocket)",
        "custom" => "Custom app",
        _ => "App",
    }
}

/// What an app of this kind does, in one sentence (call flow diagrams).
pub fn kind_help(kind: &str) -> &'static str {
    match kind {
        "conference" => "Conference room",
        "music" => "Hold music",
        "announcement" => "Plays an announcement",
        "echo" => "Echo test",
        "alias" => "Forwards to another internal number",
        "clock" => "Announces the time every 10 seconds",
        "group" => "Rings the members' phones at the same time",
        "script" => "Runs a script that reads something out (e.g. fetched from the web)",
        "gateway" => "Asks for a PIN and a number, then dials it (with a fixed prefix, or with its own permissions)",
        "audiosocket" => "Connects the call to an external voice service (AudioSocket), e.g. a voice bot",
        _ => "Own dialplan block",
    }
}
const MOH_DIR: &str = "/media/moh";


fn require_phone(app: &AppState, u: &CurrentUser) -> Result<i32, AppError> {
    let uid = u.phone_uid()?;
    if !u.is_admin && !u.may_phone {
        return Err(AppError::Forbidden(format!("No phone permission (group {}).", app.cfg.group_phone)));
    }
    Ok(uid)
}

#[derive(FromRow, Clone)]
pub struct AppRow {
    pub id: i32,
    pub number: i16,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub config: serde_json::Value,
    /// company app (no owner, managed by admins)
    #[sqlx(default)]
    pub company: bool,
}

impl AppRow {
    /// Where to go after saving/deleting
    fn back(&self) -> &'static str {
        if self.company { "/admin/apps" } else { "/" }
    }
    fn cfg(&self, key: &str) -> String {
        match self.config.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }
    fn flag(&self, key: &str) -> bool {
        self.config.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
    }
}

pub async fn apps_of(db: &PgPool, uid: i32) -> Result<Vec<AppRow>, AppError> {
    Ok(sqlx::query_as("SELECT id, number, name, kind, enabled, config FROM apps WHERE owner_user_id = $1 AND deleted_at IS NULL ORDER BY number")
        .bind(uid)
        .fetch_all(db)
        .await
        .map_err(anyhow::Error::from)?)
}

async fn own_app(db: &PgPool, u: &CurrentUser, id: i32) -> Result<AppRow, AppError> {
    let row: Option<(AppRow, Option<i32>)> = sqlx::query_as::<_, (i32, i16, String, String, bool, serde_json::Value, Option<i32>)>(
        "SELECT id, number, name, kind, enabled, config, owner_user_id FROM apps WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(anyhow::Error::from)?
    .map(|(id, number, name, kind, enabled, config, owner)| (AppRow { id, number, name, kind, enabled, config, company: owner.is_none() }, owner));
    match row {
        Some((a, owner)) if u.is_admin || (owner.is_some() && u.session.user_id == owner) => Ok(a),
        _ => Err(AppError::NotFound),
    }
}

// --- Create ---------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct NewApp {
    name: String,
    kind: String,
    /// only with PBX_NUMBERS_APP=…:choose; empty = automatic
    #[serde(default)]
    number: String,
}

pub async fn create(State(app): State<AppState>, u: CurrentUser, axum::Form(f): axum::Form<NewApp>) -> Result<Response, AppError> {
    let uid = require_phone(&app, &u)?;
    if !app.cfg.user_apps {
        return Err(AppError::Forbidden("Personal apps are switched off at this site.".into()));
    }
    if !user_kinds(&app.cfg).contains(&f.kind.as_str()) {
        return Err(AppError::BadRequest("This app type is not available at this site.".into()));
    }
    let name: String = f.name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err(AppError::BadRequest("Name missing.".into()));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM apps WHERE owner_user_id = $1 AND deleted_at IS NULL")
        .bind(uid)
        .fetch_one(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    if count >= app.cfg.apps_per_user && !u.is_admin {
        return Err(AppError::BadRequest(format!("At most {} apps per user.", app.cfg.apps_per_user)));
    }
    let chosen = if app.cfg.numbers.policy("app").choose() { f.number.as_str() } else { "" };
    let number = crate::numbers::from_form(&app.db, &app.cfg.numbers, "app", chosen, None).await?;
    let mut tx = app.db.begin().await.map_err(anyhow::Error::from)?;
    let config = match f.kind.as_str() {
        "conference" => serde_json::json!({"max_members": 20}),
        "announcement" => serde_json::json!({"repeat": 1}),
        "group" => serde_json::json!({"ring_s": 30}),
        _ => serde_json::json!({}),
    };
    let id: i32 = sqlx::query_scalar("INSERT INTO apps (owner_user_id, number, name, kind, config) VALUES ($1, $2, $3, $4, $5) RETURNING id")
        .bind(uid)
        .bind(number)
        .bind(&name)
        .bind(&f.kind)
        .bind(config)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::numbers::db_error)?;
    if f.kind == "group" {
        // the owner is the first member (can leave like everybody else)
        sqlx::query("INSERT INTO app_members (app_id, user_id) VALUES ($1, $2)").bind(id).bind(uid).execute(&mut *tx).await.map_err(anyhow::Error::from)?;
    }
    tx.commit().await.map_err(anyhow::Error::from)?;
    db::audit(&app.db, &u.session.sub, "app.add", &format!("app:{number}"), serde_json::json!({"kind": f.kind})).await?;
    Ok(Redirect::to(&format!("/apps/{id}")).into_response())
}

// --- Edit -----------------------------------------------------------------------------------

#[derive(FromRow)]
pub struct MediaOption {
    id: i32,
    name: String,
    selected: bool,
}

#[derive(Template)]
#[template(path = "app.html")]
struct AppPage {
    c: Ctx,
    a: AppRow,
    media: Vec<MediaOption>,
    /// kind "group": (user id, extension, name)
    members: Vec<(i32, i16, String)>,
    /// kind "audiosocket": the API token's (created, last used), if there is one
    token: Option<(String, String)>,
    /// a token just created: shown once
    new_token: String,
    /// the app call API's URL (kind "audiosocket")
    api_url: String,
    /// kind "audiosocket": dialling classes to choose from (key, name; never emergency)
    classes: Vec<(String, String)>,
    /// kind "audiosocket": own numbers for the caller ID (id, E.164, label)
    dids: Vec<(i32, String, String)>,
}

impl AppPage {
    fn has_class(&self, key: &str) -> bool {
        self.a.config.get("classes").and_then(|v| v.as_array()).is_some_and(|a| a.iter().any(|v| v.as_str() == Some(key)))
    }
    fn has_kind(&self, kind: &str) -> bool {
        self.a.config.get("kinds").and_then(|v| v.as_array()).is_some_and(|a| a.iter().any(|v| v.as_str() == Some(kind)))
    }
    fn did_selected(&self, id: &i32) -> bool {
        self.a.config.get("outbound_did_id").and_then(|v| v.as_i64()) == Some(*id as i64)
    }
}

/// Classes and own numbers for a voice service app's outbound calls
async fn outbound_options(db: &PgPool) -> Result<(Vec<(String, String)>, Vec<(i32, String, String)>), AppError> {
    let classes = sqlx::query_as("SELECT key, name FROM route_classes WHERE key <> 'emergency' ORDER BY builtin DESC, name")
        .fetch_all(db)
        .await
        .map_err(anyhow::Error::from)?;
    let dids = sqlx::query_as("SELECT id, e164, label FROM dids ORDER BY e164").fetch_all(db).await.map_err(anyhow::Error::from)?;
    Ok((classes, dids))
}

pub async fn edit(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    let uid = u.session.user_id.unwrap_or(0);
    // Own uploads plus global announcements
    let media = sqlx::query_as(
        "SELECT s.id, s.name, EXISTS (SELECT 1 FROM app_media m WHERE m.app_id = $2 AND m.sound_id = s.id) AS selected
         FROM sounds s WHERE NOT EXISTS (SELECT 1 FROM greetings g WHERE g.sound_id = s.id) AND s.deleted_at IS NULL AND (s.owner_user_id = $1 OR s.owner_user_id IS NULL) ORDER BY s.owner_user_id IS NULL, s.name",
    )
    .bind(uid)
    .bind(id)
    .fetch_all(&app.db)
    .await
    .map_err(anyhow::Error::from)?;
    let members = if a.kind == "group" { members_of(&app.db, id).await? } else { vec![] };
    let token = if a.kind == "audiosocket" { token_info(&app.db, id).await? } else { None };
    let api_url = format!("{}/api/v1/apps/{id}/calls", app.cfg.public_url.trim_end_matches('/'));
    let (classes, dids) = if a.kind == "audiosocket" || a.kind == "gateway" { outbound_options(&app.db).await? } else { (vec![], vec![]) };
    render(AppPage { c: Ctx::new(&app, &u), a, media, members, token, new_token: String::new(), api_url, classes, dids })
}

#[derive(Deserialize)]
pub struct AppForm {
    name: String,
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    pin: String,
    #[serde(default)]
    admin_pin: String,
    #[serde(default)]
    max_members: String,
    #[serde(default)]
    repeat: String,
    #[serde(default)]
    shuffle: Option<String>,
    #[serde(default)]
    target: String,
    #[serde(default)]
    media: Vec<i32>,
    #[serde(default)]
    ring_s: String,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    codec: String,
    #[serde(default)]
    targets: String,
    #[serde(default)]
    classes: Vec<String>,
    #[serde(default)]
    outbound_did_id: String,
    #[serde(default)]
    daily_limit: String,
    #[serde(default)]
    kinds: Vec<String>,
}

/// Internal kinds an app that places calls may reach (4-digit numbers), as in trunk rules
pub const CALL_KINDS: &[&str] = &["person", "group", "ivr", "app"];

/// Outbound permissions of an app that calls on (voice service, dial-through without prefix):
/// existing classes only (never emergency), caller ID an own number, external calls per day.
async fn outbound_cfg(db: &PgPool, f: &AppForm, cfg: &mut serde_json::Map<String, serde_json::Value>) -> Result<(), AppError> {
    let kinds: Vec<&str> = CALL_KINDS.iter().copied().filter(|k| f.kinds.iter().any(|x| x == k)).collect();
    cfg.insert("kinds".into(), kinds.into());
    let (targets, target_ids) = check_call_targets(db, &f.targets).await?;
    cfg.insert("targets".into(), targets.into());
    cfg.insert("target_users".into(), target_ids.into());
    let known: Vec<String> = sqlx::query_scalar("SELECT key FROM route_classes WHERE key <> 'emergency'").fetch_all(db).await.map_err(anyhow::Error::from)?;
    let classes: Vec<String> = f.classes.iter().filter(|c| known.contains(c)).cloned().collect();
    let did: Option<i32> = f.outbound_did_id.parse().ok();
    if let Some(d) = did {
        let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dids WHERE id = $1)").bind(d).fetch_one(db).await.map_err(anyhow::Error::from)?;
        if !ok {
            return Err(AppError::BadRequest("Caller ID: unknown number.".into()));
        }
    }
    let limit: i64 = f.daily_limit.trim().parse().unwrap_or(DEFAULT_DAILY_LIMIT).clamp(1, 1000);
    cfg.insert("classes".into(), classes.into());
    cfg.insert("outbound_did_id".into(), did.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null));
    cfg.insert("daily_limit".into(), limit.into());
    Ok(())
}

fn pin_ok(p: &str) -> bool {
    p.is_empty() || (p.len() >= 3 && p.len() <= 8 && p.chars().all(|c| c.is_ascii_digit()))
}

/// Rebuilds the MOH directory of an app: hard links to the converted media in playlist order.
async fn sync_moh(app_id: i32, media: &[i32]) -> anyhow::Result<()> {
    let dir = PathBuf::from(format!("{MOH_DIR}/app{app_id}"));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    if media.is_empty() {
        return Ok(());
    }
    tokio::fs::create_dir_all(&dir).await?;
    for (pos, sid) in media.iter().enumerate() {
        for ext in ["sln16", "alaw"] {
            let src = format!("{}/asterisk/{sid}.{ext}", sounds::MEDIA_DIR);
            let dst = dir.join(format!("{:03}-{sid}.{ext}", pos + 1));
            if tokio::fs::hard_link(&src, &dst).await.is_err() {
                tokio::fs::copy(&src, &dst).await?;
            }
        }
    }
    Ok(())
}

/// Personal apps only of the kinds this site allows users (PBX_USER_APPS), like `create`: a kind
/// removed from the list later can no longer be changed or tested (the dialplan ignores it anyway).
fn require_user_kind(app: &AppState, a: &AppRow) -> Result<(), AppError> {
    if !a.company && !user_kinds(&app.cfg).contains(&a.kind.as_str()) {
        return Err(AppError::BadRequest("This app type is not available at this site.".into()));
    }
    Ok(())
}

pub async fn save(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>, MultiForm(f): MultiForm<AppForm>) -> Result<Response, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    require_user_kind(&app, &a)?;
    let name: String = f.name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err(AppError::BadRequest("Name missing.".into()));
    }
    let mut cfg = serde_json::Map::new();
    match a.kind.as_str() {
        "conference" => {
            if !pin_ok(&f.pin) || !pin_ok(&f.admin_pin) {
                return Err(AppError::BadRequest("PINs: 3–8 digits or empty.".into()));
            }
            let max: i64 = f.max_members.parse().unwrap_or(20).clamp(2, 50);
            cfg.insert("pin".into(), f.pin.clone().into());
            cfg.insert("admin_pin".into(), f.admin_pin.clone().into());
            cfg.insert("max_members".into(), max.into());
        }
        "music" => {
            cfg.insert("shuffle".into(), f.shuffle.is_some().into());
        }
        "announcement" => {
            cfg.insert("repeat".into(), f.repeat.parse::<i64>().unwrap_or(1).clamp(1, 10).into());
        }
        "alias" => {
            // Internal numbers only (persons, call groups, devices, apps, IVRs/custom apps)
            let t = f.target.trim();
            if t.len() != 4 || !t.chars().all(|c| c.is_ascii_digit()) || t == a.number.to_string() || t.starts_with('0') {
                return Err(AppError::BadRequest("Alias target: an internal number with 4 digits.".into()));
            }
            let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM numbers WHERE number::text = $1)")
                .bind(t)
                .fetch_one(&app.db)
                .await
                .map_err(anyhow::Error::from)?;
            if !exists {
                return Err(AppError::BadRequest(format!("Alias target: {t} is not assigned.")));
            }
            // no chains: the target must not be an alias itself
            let chained: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE number::text = $1 AND kind = 'alias' AND deleted_at IS NULL)")
                .bind(t)
                .fetch_one(&app.db)
                .await
                .map_err(anyhow::Error::from)?;
            if chained {
                return Err(AppError::BadRequest("Alias target is an alias itself.".into()));
            }
            cfg.insert("target".into(), t.into());
        }
        "group" => {
            let prefix = f.prefix.trim();
            if !crate::admin::valid_caller_prefix(prefix) {
                return Err(AppError::BadRequest("Caller name prefix: at most 8 characters, no , ; : \" \\ | < >".into()));
            }
            cfg.insert("ring_s".into(), f.ring_s.parse::<i64>().unwrap_or(30).clamp(10, 120).into());
            cfg.insert("prefix".into(), prefix.into());
        }
        "script" => {
            let src = f.source.replace("\r\n", "\n");
            if src.len() > crate::script::MAX_SOURCE {
                return Err(AppError::BadRequest("Script too long (20 KB).".into()));
            }
            crate::script::check(&src).map_err(|e| AppError::BadRequest(format!("Script: {e}")))?;
            cfg.insert("source".into(), src.into());
        }
        "gateway" => {
            if !a.company || !u.is_admin {
                return Err(AppError::Forbidden("Dial-throughs are organization apps.".into()));
            }
            // PIN: the admin decides without a prefix (the page warns); with a prefix it is required,
            // since that mode dials with a one-shot permission, without classes or daily limit
            let t = f.target.trim();
            if f.pin.is_empty() && !t.is_empty() {
                return Err(AppError::BadRequest("PIN: required with a prefix (3–12 digits).".into()));
            }
            if !f.pin.is_empty() && !(f.pin.len() >= 3 && f.pin.len() <= 12 && f.pin.chars().all(|c| c.is_ascii_digit())) {
                return Err(AppError::BadRequest("PIN: 3–12 digits or empty.".into()));
            }
            if !t.is_empty() {
                if t.len() > 8 || !t.chars().all(|c| c.is_ascii_digit()) {
                    return Err(AppError::BadRequest("Prefix: 1–8 digits (e.g. 78 for a site) or empty.".into()));
                }
                // the prefix must lead to a dial rule, otherwise every call ends in "invalid"
                let routed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbound_routes WHERE action = 'route' AND $1 LIKE match_prefix || '%')")
                    .bind(t)
                    .fetch_one(&app.db)
                    .await
                    .map_err(anyhow::Error::from)?;
                if !routed {
                    return Err(AppError::BadRequest(format!("Prefix {t}: no dial rule routes it.")));
                }
            }
            cfg.insert("pin".into(), f.pin.clone().into());
            cfg.insert("target".into(), t.into());
            // without a prefix: the app's own permissions
            outbound_cfg(&app.db, &f, &mut cfg).await?;
        }
        "audiosocket" => {
            if !a.company || !u.is_admin {
                return Err(AppError::Forbidden("AudioSocket apps are organization apps.".into()));
            }
            let t = check_audiosocket_target(&f.target).map_err(AppError::BadRequest)?;
            if !f.pin.is_empty() && !(f.pin.len() >= 4 && f.pin.len() <= 12 && f.pin.chars().all(|c| c.is_ascii_digit())) {
                return Err(AppError::BadRequest("PIN: 4–12 digits or empty.".into()));
            }
            let codec = if f.codec == "slin" { "slin" } else { "slin16" };
            cfg.insert("target".into(), t.into());
            cfg.insert("pin".into(), f.pin.clone().into());
            cfg.insert("codec".into(), codec.into());
            outbound_cfg(&app.db, &f, &mut cfg).await?;
        }
        _ => {}
    }
    // Media: only own uploads or global announcements; announcement uses the first selected one
    let uid = u.session.user_id.unwrap_or(0);
    let allowed: Vec<i32> = sqlx::query_scalar("SELECT id FROM sounds WHERE deleted_at IS NULL AND (owner_user_id = $1 OR owner_user_id IS NULL)")
        .bind(uid)
        .fetch_all(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    let mut media: Vec<i32> = f.media.iter().copied().filter(|m| allowed.contains(m) || u.is_admin).collect();
    // keep the first occurrence of each id (order matters for playlists), drop later duplicates
    let mut seen = std::collections::HashSet::new();
    media.retain(|m| seen.insert(*m));
    if a.kind == "announcement" {
        media.truncate(1);
    }
    if !matches!(a.kind.as_str(), "conference" | "music" | "announcement") {
        media.clear();
    }

    let mut tx = app.db.begin().await.map_err(anyhow::Error::from)?;
    sqlx::query("UPDATE apps SET name = $2, enabled = $3, config = $4 WHERE id = $1")
        .bind(id)
        .bind(&name)
        .bind(f.enabled.is_some())
        .bind(serde_json::Value::Object(cfg))
        .execute(&mut *tx)
        .await
        .map_err(anyhow::Error::from)?;
    sqlx::query("DELETE FROM app_media WHERE app_id = $1").bind(id).execute(&mut *tx).await.map_err(anyhow::Error::from)?;
    for (pos, sid) in media.iter().enumerate() {
        sqlx::query("INSERT INTO app_media (app_id, sound_id, position) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(sid)
            .bind(pos as i16)
            .execute(&mut *tx)
            .await
            .map_err(anyhow::Error::from)?;
    }
    tx.commit().await.map_err(anyhow::Error::from)?;
    sync_moh(id, &media).await.map_err(|e| AppError::Internal(e.context("music on hold")))?;
    db::audit(&app.db, &u.session.sub, "app.edit", &format!("app:{}", a.number), serde_json::json!({"media": media.len()})).await?;
    Ok(Redirect::to(a.back()).into_response())
}

pub async fn delete(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    // numbers, rules and forwards that lead to the app would end in "service not available"
    let refs: Vec<String> = sqlx::query_scalar(&crate::admin::target_refs("SELECT id FROM targets WHERE app_id = $2"))
        .bind(0)
        .bind(id)
        .fetch_all(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    if !refs.is_empty() {
        return Err(AppError::BadRequest(format!("App {} is still a call target: {}. Change these first.", a.number, refs.join(", "))));
    }
    sqlx::query("UPDATE apps SET deleted_at = now(), enabled = false WHERE id = $1").bind(id).execute(&app.db).await.map_err(anyhow::Error::from)?;
    let _ = sync_moh(id, &[]).await;
    db::audit(&app.db, &u.session.sub, "app.delete", &format!("app:{}", a.number), serde_json::json!({})).await?;
    Ok(Redirect::to(a.back()).into_response())
}

// --- My media ------------------------------------------------------------------------------

#[derive(FromRow)]
pub struct MyMedia {
    id: i32,
    name: String,
    duration_s: Option<f64>,
    used: i64,
}

#[derive(Template)]
#[template(path = "media.html")]
struct MediaPage {
    c: Ctx,
    media: Vec<MyMedia>,
    used_mb: f64,
    quota_mb: i64,
    user_moh: bool,
    hold_shuffle: bool,
    hold_tracks: Vec<crate::moh::TrackChoice>,
}

async fn used_bytes(uid: i32, db: &PgPool) -> i64 {
    let ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM sounds WHERE owner_user_id = $1 AND deleted_at IS NULL")
        .bind(uid)
        .fetch_all(db)
        .await
        .unwrap_or_default();
    let mut total = 0;
    for id in ids {
        for ext in ["sln16", "alaw"] {
            if let Ok(m) = tokio::fs::metadata(format!("{}/asterisk/{id}.{ext}", sounds::MEDIA_DIR)).await {
                total += m.len() as i64;
            }
        }
    }
    total
}

pub async fn media(State(app): State<AppState>, u: CurrentUser) -> Result<Response, AppError> {
    let uid = require_phone(&app, &u)?;
    let media = sqlx::query_as(
        "SELECT s.id, s.name, s.duration_s::float8 AS duration_s,
                (SELECT count(*) FROM app_media m WHERE m.sound_id = s.id) + (SELECT count(*) FROM moh_media m WHERE m.sound_id = s.id) AS used
         FROM sounds s WHERE NOT EXISTS (SELECT 1 FROM greetings g WHERE g.sound_id = s.id) AND s.owner_user_id = $1 AND s.deleted_at IS NULL ORDER BY s.name",
    )
    .bind(uid)
    .fetch_all(&app.db)
    .await
    .map_err(anyhow::Error::from)?;
    let used_mb = used_bytes(uid, &app.db).await as f64 / 1_048_576.0;
    let (hold_shuffle, hold_tracks) = if app.cfg.user_moh { crate::moh::personal(&app.db, uid).await? } else { (true, vec![]) };
    render(MediaPage { c: Ctx::new(&app, &u), media, used_mb, quota_mb: app.cfg.media_quota_mb, user_moh: app.cfg.user_moh, hold_shuffle, hold_tracks })
}

pub async fn media_upload(State(app): State<AppState>, u: CurrentUser, mut mp: Multipart) -> Result<Response, AppError> {
    let uid = require_phone(&app, &u)?;
    if used_bytes(uid, &app.db).await >= app.cfg.media_quota_mb * 1_048_576 {
        return Err(AppError::BadRequest("Storage quota reached.".into()));
    }
    let mut name = String::new();
    let mut file: Option<(String, axum::body::Bytes)> = None;
    while let Some(field) = mp.next_field().await.map_err(|e| AppError::BadRequest(e.to_string()))? {
        match field.name() {
            Some("name") => name = field.text().await.unwrap_or_default().trim().to_string(),
            Some("file") => {
                let fname = field.file_name().unwrap_or("upload").to_string();
                file = Some((fname, field.bytes().await.map_err(|e| AppError::BadRequest(e.to_string()))?));
            }
            _ => {}
        }
    }
    let (fname, data) = file.filter(|(_, d)| !d.is_empty()).ok_or_else(|| AppError::BadRequest("No file.".into()))?;
    if name.is_empty() {
        name = fname.rsplit_once('.').map(|(n, _)| n.to_string()).unwrap_or(fname.clone());
    }
    let name: String = name.chars().take(60).collect();
    let id: i32 = sqlx::query_scalar("INSERT INTO sounds (name, language, file_path, source_name, owner_user_id) VALUES ($1, 'de', '', $2, $3) RETURNING id")
        .bind(&name)
        .bind(&fname)
        .bind(uid)
        .fetch_one(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    let tmp = std::env::temp_dir().join(format!("upload-{id}"));
    tokio::fs::write(&tmp, &data).await.map_err(anyhow::Error::from)?;
    let res = sounds::convert(&tmp, id).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    match res {
        Ok(dur) => {
            sqlx::query("UPDATE sounds SET file_path = id::text, duration_s = $2 WHERE id = $1")
                .bind(id)
                .bind(dur)
                .execute(&app.db)
                .await
                .map_err(anyhow::Error::from)?;
            db::audit(&app.db, &u.session.sub, "media.add", &format!("sound:{id}"), serde_json::json!({"name": name})).await?;
            Ok(Redirect::to("/media").into_response())
        }
        Err(e) => {
            sqlx::query("DELETE FROM sounds WHERE id = $1").bind(id).execute(&app.db).await.map_err(anyhow::Error::from)?;
            Err(AppError::BadRequest(format!("The file could not be converted: {e}")))
        }
    }
}

pub async fn media_delete(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let uid = require_phone(&app, &u)?;
    let n = sqlx::query(
        "UPDATE sounds s SET deleted_at = now() WHERE id = $1 AND owner_user_id = $2 AND deleted_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM app_media m WHERE m.sound_id = s.id)
           AND NOT EXISTS (SELECT 1 FROM moh_media m WHERE m.sound_id = s.id)",
    )
    .bind(id)
    .bind(uid)
    .execute(&app.db)
    .await
    .map_err(anyhow::Error::from)?
    .rows_affected();
    if n == 0 {
        return Err(AppError::BadRequest("The file is still used by an app or your hold music.".into()));
    }
    for f in [format!("asterisk/{id}.sln16"), format!("asterisk/{id}.alaw"), format!("preview/{id}.ogg")] {
        let _ = tokio::fs::remove_file(format!("{}/{f}", sounds::MEDIA_DIR)).await;
    }
    db::audit(&app.db, &u.session.sub, "media.delete", &format!("sound:{id}"), serde_json::json!({})).await?;
    Ok(Redirect::to("/media").into_response())
}

/// Preview of own media (admins: any).
pub async fn media_preview(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let uid = u.session.user_id.unwrap_or(0);
    let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sounds WHERE id = $1 AND deleted_at IS NULL AND (owner_user_id = $2 OR owner_user_id IS NULL OR $3))")
        .bind(id)
        .bind(uid)
        .bind(u.is_admin)
        .fetch_one(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    if !ok {
        return Err(AppError::NotFound);
    }
    let data = tokio::fs::read(format!("{}/preview/{id}.ogg", sounds::MEDIA_DIR)).await.map_err(|_| AppError::NotFound)?;
    Ok(([(axum::http::header::CONTENT_TYPE, "audio/ogg")], axum::body::Body::from(data)).into_response())
}

// --- Company apps (admin) ------------------------------------------------------------------

pub async fn company_apps(db: &PgPool) -> Result<Vec<AppRow>, AppError> {
    Ok(sqlx::query_as(
        "SELECT id, number, name, kind, enabled, config, true AS company FROM apps
         WHERE owner_user_id IS NULL AND deleted_at IS NULL ORDER BY number",
    )
    .fetch_all(db)
    .await
    .map_err(anyhow::Error::from)?)
}

#[derive(Deserialize)]
pub struct NewCompanyApp {
    #[serde(default)]
    number: String,
    name: String,
    kind: String,
}

/// Admins create company apps (number from the company range; empty = next free).
pub async fn company_create(State(app): State<AppState>, crate::auth::Admin(u): crate::auth::Admin, axum::Form(f): axum::Form<NewCompanyApp>) -> Result<Response, AppError> {
    if !KINDS.contains(&f.kind.as_str()) {
        return Err(AppError::BadRequest("Unknown app type.".into()));
    }
    let name: String = f.name.trim().chars().take(40).collect();
    if name.is_empty() {
        return Err(AppError::BadRequest("Name missing.".into()));
    }
    let number = crate::numbers::from_form(&app.db, &app.cfg.numbers, "company_app", &f.number, None).await?;
    let config = match f.kind.as_str() {
        "conference" => serde_json::json!({"max_members": 50}),
        "announcement" => serde_json::json!({"repeat": 1}),
        "group" => serde_json::json!({"ring_s": 30}),
        "audiosocket" => serde_json::json!({"codec": "slin16", "kinds": ["person"]}),
        "gateway" => serde_json::json!({"kinds": ["person", "group"]}),
        _ => serde_json::json!({}),
    };
    let id: i32 = sqlx::query_scalar("INSERT INTO apps (owner_user_id, number, name, kind, config) VALUES (NULL, $1, $2, $3, $4) RETURNING id")
        .bind(number)
        .bind(&name)
        .bind(&f.kind)
        .bind(config)
        .fetch_one(&app.db)
        .await
        .map_err(crate::numbers::db_error)?;
    db::audit(&app.db, &u.session.sub, "app.add", &format!("app:{number}"), serde_json::json!({"kind": f.kind, "company": true})).await?;
    Ok(Redirect::to(&format!("/apps/{id}")).into_response())
}

// --- Call group apps: members ----------------------------------------------------------------

async fn members_of(db: &PgPool, app_id: i32) -> Result<Vec<(i32, i16, String)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT u.id, u.extension, u.display_name FROM app_members m JOIN users u ON u.id = m.user_id
         WHERE m.app_id = $1 AND u.deleted_at IS NULL ORDER BY m.added_at, u.extension",
    )
    .bind(app_id)
    .fetch_all(db)
    .await
    .map_err(anyhow::Error::from)?)
}

#[derive(Deserialize)]
pub struct MemberForm {
    extension: String,
}

/// POST /apps/{id}/members: the owner (or an admin) adds a person by extension.
pub async fn member_add(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>, axum::Form(f): axum::Form<MemberForm>) -> Result<Response, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    if a.kind != "group" {
        return Err(AppError::NotFound);
    }
    let ext = f.extension.trim();
    let uid: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE extension::text = $1 AND enabled AND deleted_at IS NULL")
        .bind(ext)
        .fetch_optional(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    let Some(uid) = uid else { return Err(AppError::BadRequest(format!("No active person with extension {ext}."))) };
    sqlx::query("INSERT INTO app_members (app_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(uid)
        .execute(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    db::audit(&app.db, &u.session.sub, "app.member_add", &format!("app:{}", a.number), serde_json::json!({"extension": ext})).await?;
    Ok(Redirect::to(&format!("/apps/{id}#members")).into_response())
}

/// POST /apps/{id}/members/{uid}/delete: the owner (or an admin) removes a member.
pub async fn member_remove(State(app): State<AppState>, u: CurrentUser, Path((id, uid)): Path<(i32, i32)>) -> Result<Response, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    sqlx::query("DELETE FROM app_members WHERE app_id = $1 AND user_id = $2").bind(id).bind(uid).execute(&app.db).await.map_err(anyhow::Error::from)?;
    db::audit(&app.db, &u.session.sub, "app.member_remove", &format!("app:{}", a.number), serde_json::json!({"user_id": uid})).await?;
    Ok(Redirect::to(&format!("/apps/{id}#members")).into_response())
}

/// Call group apps the person is a member of (start page): (app id, number, name, owner name).
pub async fn memberships(db: &PgPool, uid: i32) -> Result<Vec<(i32, i16, String, String)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT a.id, a.number, a.name, COALESCE(o.display_name, '') FROM app_members m JOIN apps a ON a.id = m.app_id
         LEFT JOIN users o ON o.id = a.owner_user_id
         WHERE m.user_id = $1 AND a.deleted_at IS NULL AND a.kind = 'group' ORDER BY a.number",
    )
    .bind(uid)
    .fetch_all(db)
    .await
    .map_err(anyhow::Error::from)?)
}

/// POST /me/app-groups/{id}/leave: a member leaves a call group app.
pub async fn leave(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let uid = u.phone_uid()?;
    let n = sqlx::query("DELETE FROM app_members WHERE app_id = $1 AND user_id = $2")
        .bind(id)
        .bind(uid)
        .execute(&app.db)
        .await
        .map_err(anyhow::Error::from)?
        .rows_affected();
    if n > 0 {
        db::audit(&app.db, &u.session.sub, "app.member_leave", &format!("app-id:{id}"), serde_json::json!({})).await?;
    }
    Ok(Redirect::to("/#groups").into_response())
}

// --- AudioSocket apps: target, call API ----------------------------------------------------------

/// The AudioSocket service's address: IPv4:port (it goes into the Dial string), no wildcard,
/// broadcast or multicast address, no port 0.
pub fn check_audiosocket_target(s: &str) -> Result<String, String> {
    let s = s.trim();
    let addr: std::net::SocketAddrV4 = s.parse().map_err(|_| "Service address: IPv4:port, e.g. 10.0.0.5:9093.".to_string())?;
    let ip = addr.ip();
    if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || addr.port() == 0 {
        return Err("Service address: a single host and a port (not 0.0.0.0, broadcast or multicast).".into());
    }
    Ok(addr.to_string())
}

/// Persons the API may call: extensions separated by commas or spaces, each a person (not deleted;
/// a disabled one is refused when called); empty = every active person. Returns the extensions
/// as "1000,1001" (shown on the page) and the persons' ids, which the API checks: an extension
/// given to somebody else later does not make that person callable.
async fn check_call_targets(db: &PgPool, s: &str) -> Result<(String, Vec<i32>), AppError> {
    let mut out: Vec<String> = vec![];
    let mut ids: Vec<i32> = vec![];
    for t in s.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()) {
        if t.len() != 4 || !t.chars().all(|c| c.is_ascii_digit()) || t.starts_with('0') {
            return Err(AppError::BadRequest(format!("Persons to call: {t} is no extension (4 digits).")));
        }
        let id: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE extension::text = $1 AND deleted_at IS NULL")
            .bind(t)
            .fetch_optional(db)
            .await
            .map_err(anyhow::Error::from)?;
        let Some(id) = id else { return Err(AppError::BadRequest(format!("Persons to call: {t} is no person."))) };
        if !ids.contains(&id) {
            out.push(t.to_string());
            ids.push(id);
        }
    }
    Ok((out.join(","), ids))
}

/// "8-4-4-4-12" hex digits: the service's correlation id, which goes into the Dial string and comes
/// back as the first AudioSocket frame
pub fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(s.as_bytes()))
}

/// (created, last used) of the app's API token, formatted for the page
async fn token_info(db: &PgPool, app_id: i32) -> Result<Option<(String, String)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT to_char(created_at, 'YYYY-MM-DD HH24:MI'), COALESCE(to_char(last_used_at, 'YYYY-MM-DD HH24:MI'), '') FROM app_api_tokens WHERE app_id = $1",
    )
    .bind(app_id)
    .fetch_optional(db)
    .await
    .map_err(anyhow::Error::from)?)
}

async fn audiosocket_app(app: &AppState, u: &CurrentUser, id: i32) -> Result<AppRow, AppError> {
    let a = own_app(&app.db, u, id).await?;
    if a.kind != "audiosocket" || !a.company || !u.is_admin {
        return Err(AppError::NotFound);
    }
    Ok(a)
}

/// POST /apps/{id}/token: a new API token (replaces the old one), shown once on the page.
pub async fn token_create(State(app): State<AppState>, crate::auth::Admin(u): crate::auth::Admin, Path(id): Path<i32>) -> Result<Response, AppError> {
    let a = audiosocket_app(&app, &u, id).await?;
    let token = format!("pbxapp_{}", hex::encode(rand::Rng::r#gen::<[u8; 32]>(&mut rand::rngs::OsRng)));
    sqlx::query(
        "INSERT INTO app_api_tokens (app_id, token_sha256) VALUES ($1, $2)
         ON CONFLICT (app_id) DO UPDATE SET token_sha256 = EXCLUDED.token_sha256, created_at = now(), last_used_at = NULL",
    )
    .bind(id)
    .bind(sha256_hex(&token))
    .execute(&app.db)
    .await
    .map_err(anyhow::Error::from)?;
    db::audit(&app.db, &u.session.sub, "app.token_create", &format!("app:{}", a.number), serde_json::json!({})).await?;
    let token_row = token_info(&app.db, id).await?;
    let api_url = format!("{}/api/v1/apps/{id}/calls", app.cfg.public_url.trim_end_matches('/'));
    let (classes, dids) = outbound_options(&app.db).await?;
    let mut resp = render(AppPage { c: Ctx::new(&app, &u), a, media: vec![], members: vec![], token: token_row, new_token: token, api_url, classes, dids })?;
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    Ok(resp)
}

/// POST /apps/{id}/token/delete: revokes the API token.
pub async fn token_delete(State(app): State<AppState>, crate::auth::Admin(u): crate::auth::Admin, Path(id): Path<i32>) -> Result<Response, AppError> {
    let a = audiosocket_app(&app, &u, id).await?;
    sqlx::query("DELETE FROM app_api_tokens WHERE app_id = $1").bind(id).execute(&app.db).await.map_err(anyhow::Error::from)?;
    db::audit(&app.db, &u.session.sub, "app.token_delete", &format!("app:{}", a.number), serde_json::json!({})).await?;
    Ok(Redirect::to(&format!("/apps/{id}#api")).into_response())
}

/// external calls per app and 24 hours unless the app sets its own (1–1000)
const DEFAULT_DAILY_LIMIT: i64 = 50;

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
/// number, at most daily_limit per 24 hours. Local/<number>@app-call-out goes through sub-outbound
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
    if app.cfg.emergency_numbers.iter().any(|e| *e == n) {
        return api_error(StatusCode::FORBIDDEN, "emergency numbers cannot be called by an app");
    }
    let limit = config.get("daily_limit").and_then(|v| v.as_i64()).unwrap_or(DEFAULT_DAILY_LIMIT);
    let used: Result<i64, _> = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor = $1 AND action = 'app.api_call_out' AND at > now() - interval '24 hours'")
        .bind(format!("app:{number}"))
        .fetch_one(&app.db)
        .await;
    match used {
        Ok(n) if n >= limit => return api_error(StatusCode::TOO_MANY_REQUESTS, &format!("daily limit of {limit} external calls reached")),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("app call API: {e:#}");
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "database");
        }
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
    // the audit entry counts for the daily limit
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
struct InboundCall {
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
async fn internal_inbound(axum::Form(f): axum::Form<InboundCall>) -> &'static str {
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

// --- Script apps -------------------------------------------------------------------------------

/// Runs the script of an app and speaks its output: Playback paths, or an error message.
async fn run_script(app: &AppState, a: &AppRow, caller: &str, lang: &str) -> Result<(Vec<String>, crate::script::Output), String> {
    let Some(tts) = app.cfg.tts.clone() else { return Err("Text to speech is not configured (PBX_TTS).".into()) };
    let src = a.cfg("source");
    let out = match crate::script::run(&src, caller, lang, app.cfg.script_http_allow.clone()).await {
        Ok(o) => o,
        Err((msg, _)) => return Err(msg),
    };
    let mut files = vec![];
    for (l, text) in &out.says {
        files.push(crate::tts::speak(&tts, l, text).await.map_err(|e| format!("TTS: {e:#}"))?);
    }
    Ok((files, out))
}

#[derive(serde::Serialize)]
pub struct TestResult {
    ok: bool,
    says: Vec<String>,
    log: Vec<String>,
    error: String,
}

/// POST /apps/{id}/test: runs the saved script as if called by the owner, shows text and log.
pub async fn script_test(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<axum::Json<TestResult>, AppError> {
    let a = own_app(&app.db, &u, id).await?;
    if a.kind != "script" {
        return Err(AppError::NotFound);
    }
    require_user_kind(&app, &a)?;
    let caller = match u.session.user_id {
        Some(uid) => db::user_extension(&app.db, uid).await.map(|e| e.to_string()).unwrap_or_default(),
        None => String::new(),
    };
    let lang = u.lang.code();
    let res = match crate::script::run(&a.cfg("source"), &caller, lang, app.cfg.script_http_allow.clone()).await {
        Ok(o) => TestResult { ok: true, says: o.says.into_iter().map(|(_, t)| t).collect(), log: o.log, error: String::new() },
        Err((msg, o)) => TestResult { ok: false, says: o.says.into_iter().map(|(_, t)| t).collect(), log: o.log, error: msg },
    };
    db::audit(&app.db, &u.session.sub, "app.script_test", &format!("app:{}", a.number), serde_json::json!({"ok": res.ok})).await?;
    Ok(axum::Json(res))
}

#[derive(Deserialize)]
struct ScriptCall {
    id: i32,
    #[serde(default)]
    caller: String,
    #[serde(default)]
    lang: String,
}

/// POST /internal/app/script (dialplan sub-app exten script): "ok,<file>,<file>…" or "err".
async fn internal_script(State(app): State<AppState>, axum::Form(f): axum::Form<ScriptCall>) -> String {
    let row: Option<(i32, i16, String, String, bool, serde_json::Value)> =
        sqlx::query_as("SELECT a.id, a.number, a.name, a.kind, a.enabled, a.config FROM apps a WHERE a.id = $1 AND a.kind = 'script' AND a.deleted_at IS NULL AND a.id IN (SELECT id FROM app_dialplan)")
            .bind(f.id)
            .fetch_optional(&app.db)
            .await
            .ok()
            .flatten();
    let Some((id, number, name, kind, enabled, config)) = row else { return "err".into() };
    let a = AppRow { id, number, name, kind, enabled, config, company: false };
    let caller: String = f.caller.chars().filter(|c| c.is_ascii_digit() || *c == '+').take(20).collect();
    match run_script(&app, &a, &caller, &f.lang).await {
        Ok((files, _)) => std::iter::once("ok".to_string()).chain(files).collect::<Vec<_>>().join(","),
        Err(e) => {
            tracing::info!("script app {number}: {e}");
            "err".into()
        }
    }
}

#[derive(Deserialize)]
struct PinFail {
    id: i32,
    /// "gateway" (dial-through PIN), "conference" (room PIN), "moderator" (moderator PIN via *0),
    /// "audiosocket" (AudioSocket app PIN)
    what: String,
    #[serde(default)]
    caller: String,
    /// failures counted in the current 15-minute window (empty while locked)
    #[serde(default)]
    count: String,
    /// "1": the app's PIN is locked (just now or still)
    #[serde(default)]
    locked: String,
}

/// POST /internal/app/pinfail (dialplan sub-pinfail): a wrong app PIN. Counting and the lock live in
/// the Asterisk database (they work without patchbay-web); this only writes the audit log, which /monitor
/// reads (`monitor.rs`, service "PBX App PINs").
async fn internal_pinfail(State(app): State<AppState>, axum::Form(f): axum::Form<PinFail>) -> &'static str {
    let number: Option<i16> = sqlx::query_scalar("SELECT number FROM apps WHERE id = $1").bind(f.id).fetch_optional(&app.db).await.ok().flatten();
    let caller: String = f.caller.chars().filter(|c| c.is_ascii_digit() || *c == '+').take(20).collect();
    let what: String = f.what.chars().filter(|c| c.is_ascii_lowercase()).take(20).collect();
    let locked = f.locked == "1";
    let object = number.map(|n| format!("app:{n}")).unwrap_or_else(|| format!("app-id:{}", f.id));
    let details = serde_json::json!({"what": what, "caller": caller, "count": f.count.parse::<i64>().ok(), "locked": locked});
    match db::audit(&app.db, "system:asterisk", "app.pin_failed", &object, details).await {
        Ok(()) => "ok",
        Err(e) => {
            tracing::warn!("audit of a wrong PIN for {object} failed: {e:#}");
            "err"
        }
    }
}

pub fn internal_router(app: AppState) -> axum::Router {
    axum::Router::new()
        .route("/internal/app/script", axum::routing::post(internal_script))
        .route("/internal/app/pinfail", axum::routing::post(internal_pinfail))
        .route("/internal/app/inbound", axum::routing::post(internal_inbound))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audiosocket_targets() {
        assert_eq!(check_audiosocket_target(" 10.206.99.60:9093 ").as_deref(), Ok("10.206.99.60:9093"));
        for bad in ["0.0.0.0:9093", "10.0.0.1:0", "255.255.255.255:1", "224.0.0.1:9093", "10.0.0.1", "host:9093", "[::1]:9093", "10.0.0.1:9093/x", "10.0.0.1:9093&IAX2/x"] {
            assert!(check_audiosocket_target(bad).is_err(), "{bad}");
        }
    }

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
