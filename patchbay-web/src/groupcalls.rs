// SPDX-License-Identifier: GPL-3.0-or-later
//! Call log of a call group for its members: every call that reached the group (recorded flows,
//! call_flows), what became of it (answered by whom, passed on, mailbox, missed) and, for calls
//! nobody took, whether someone called the number back afterwards (CDR: outgoing calls of any
//! device), so that members see what is still open and nobody calls back twice.

use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, State},
    response::Response,
};

use crate::{
    AppError, AppState,
    auth::CurrentUser,
    callflow::{Names, dialable},
    calltrack::Flow,
    ui::{Ctx, render},
};

/// A contact with a caller after their call: when, "DD.MM.YY HH:MI", who, got through, the caller
/// called again (else someone called them back)
#[derive(Clone)]
struct Back {
    at: chrono::DateTime<chrono::Utc>,
    when: String,
    who: String,
    reached: bool,
    inbound: bool,
}

/// Calls shown (newest first); older ones are in the admin log.
const LIMIT: i64 = 300;
const DAYS: i32 = 90;

pub struct GroupCall {
    pub when: String,
    /// number to call back (external or internal), if any
    pub num: Option<String>,
    /// caller as text when there is nothing to dial ("1020 Tim" or "unknown")
    pub caller: String,
    pub name: String,
    /// English UI key: "answered", "answered elsewhere", "transferred", "voicemail", "missed"
    pub result: &'static str,
    pub ok: bool,
    /// who answered, or where the call went on
    pub detail: String,
    /// for calls nobody answered: the first contact afterwards (call back or the caller again)
    pub callback: Option<Contact>,
}

pub struct Contact {
    pub when: String,
    pub who: String,
    /// got through (else only an attempt)
    pub reached: bool,
    /// the caller called again and was answered (else a call back)
    pub inbound: bool,
}

/// Raw result of one call for this group (pure, tested).
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// answered within the group: who (endpoint) or, for a mobile reached over a trunk, the number
    Answered(String),
    /// the group did not take it, a later step did: (endpoint or number, next internal number)
    Elsewhere(String, Option<String>),
    /// already answered before it reached the group (e.g. transferred there): calltrack records
    /// no second answer, so whether a member took it is unknown
    Transferred,
    Voicemail,
    Missed,
}

/// Who answered: the device endpoint, or for a trunk leg (a member's mobile, a forward) the number
/// dialled on it, so it can be named.
fn answerer(f: &Flow) -> String {
    let ep = f.answered_by.clone().unwrap_or_default();
    match f.dials.iter().find(|d| d.ep == ep && d.is_trunk() && d.status == "ANSWER") {
        Some(d) => d.to.clone(),
        None => ep,
    }
}

/// What happened to `f` from the point of view of the group `number` (None: the group is not in it).
pub fn outcome(f: &Flow, number: &str) -> Option<Outcome> {
    let i = f.steps.iter().position(|s| s.kind == "group" && s.number == number)?;
    let next = f.steps.get(i + 1).map(|s| s.number.clone());
    // the steps run one after another; a group that timed out is recorded as "missed" or "passed"
    if f.steps[i].state == "answered" {
        return Some(Outcome::Answered(answerer(f)));
    }
    if f.steps[..i].iter().any(|s| s.state == "answered") {
        return Some(Outcome::Transferred);
    }
    Some(if f.answered_by.is_some() {
        Outcome::Elsewhere(answerer(f), next)
    } else if f.voicemail {
        Outcome::Voicemail
    } else {
        Outcome::Missed
    })
}

/// Key to compare a caller with a number dialled later: E.164 if possible, else the digits.
fn key(n: &str, cc: &str) -> Option<String> {
    let n = n.trim();
    if n.is_empty() {
        return None;
    }
    crate::blocklist::full_number(n, cc).or_else(|| Some(n.chars().filter(|c| c.is_ascii_digit()).collect::<String>()).filter(|d| !d.is_empty()))
}

#[derive(Template)]
#[template(path = "group_calls.html")]
struct GroupCallsPage {
    c: Ctx,
    number: i16,
    name: String,
    calls: Vec<GroupCall>,
    days: i32,
}

/// GET /groups/{id}/calls: members of the group and admins.
pub async fn page(State(app): State<AppState>, u: CurrentUser, Path(id): Path<i32>) -> Result<Response, AppError> {
    let g: Option<(i16, String)> = sqlx::query_as("SELECT number, name FROM groups WHERE id = $1 AND deleted_at IS NULL")
        .bind(id)
        .fetch_optional(&app.db)
        .await
        .map_err(anyhow::Error::from)?;
    let Some((number, name)) = g else { return Err(AppError::NotFound) };
    if !u.is_admin {
        let uid = u.phone_uid()?;
        let member: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM group_members WHERE group_id = $1 AND user_id = $2 AND enabled)")
            .bind(id)
            .bind(uid)
            .fetch_one(&app.db)
            .await
            .map_err(anyhow::Error::from)?;
        if !member {
            return Err(AppError::Forbidden("Only members of this group see its calls.".into()));
        }
    }
    let calls = calls(&app, &number.to_string()).await?;
    let c = Ctx::new(&app, &u);
    let calls = calls.into_iter().map(|k| GroupCall { caller: if k.caller.is_empty() { c.t.s("unknown").into() } else { k.caller }, ..k }).collect();
    render(GroupCallsPage { c, number, name, calls, days: DAYS })
}

async fn calls(app: &AppState, number: &str) -> anyhow::Result<Vec<GroupCall>> {
    let db = &app.db;
    let cc = app.cfg.country_code.as_str();
    let names = Names::load(db).await?;
    let filter = serde_json::json!({"steps": [{"kind": "group", "number": number}]});
    let rows: Vec<(String, chrono::DateTime<chrono::Utc>, serde_json::Value)> = sqlx::query_as(
        "SELECT to_char(started_at, 'DD.MM.YY HH24:MI'), started_at, flow FROM call_flows
         WHERE flow @> $1 AND started_at > now() - make_interval(days => $2)
         ORDER BY started_at DESC LIMIT $3",
    )
    .bind(&filter)
    .bind(DAYS)
    .bind(LIMIT)
    .fetch_all(db)
    .await?;

    struct Raw {
        when: String,
        at: chrono::DateTime<chrono::Utc>,
        num: Option<String>,
        /// shown when there is nothing to dial
        caller: String,
        /// name the caller sent, or the person for internal callers
        sent: String,
        /// numbers a call back may have gone to (the number, and a name that is a number)
        keys: Vec<String>,
        outcome: Outcome,
    }
    let mut raw = vec![];
    for (when, at, flow) in rows {
        let Ok(f) = serde_json::from_value::<Flow>(flow) else { continue };
        let Some(outcome) = outcome(&f, number) else { continue };
        // internal caller ("1020 Tim"): called back by the extension; external: by the number
        let (num, caller, sent) = match names.device_owner(&f.origin.ep) {
            Some((ext, person)) => (Some(ext.to_string()), format!("{ext} {person}"), person.to_string()),
            None => {
                let n = f.origin.num.trim().to_string();
                (dialable(&n).then(|| n.clone()), n, f.origin.name.trim().to_string())
            }
        };
        // a caller ID name that is a number (seen with some providers: network number + the
        // number the caller set) counts too
        let keys = [num.as_deref().unwrap_or_default(), sent.as_str()].iter().filter(|n| dialable(n)).filter_map(|n| key(n, cc)).collect();
        raw.push(Raw { when, at, num, caller, sent, keys, outcome });
    }

    let open_since = raw.iter().filter(|r| matches!(r.outcome, Outcome::Missed | Outcome::Voicemail)).map(|r| r.at).min();
    let backs = match open_since {
        Some(since) => contacts_since(db, &names, cc, since).await?,
        None => HashMap::new(),
    };

    let e164s: Vec<String> = {
        let mut v: Vec<String> = raw.iter().filter_map(|r| r.num.as_deref().and_then(|n| crate::blocklist::full_number(n, cc))).collect();
        v.sort();
        v.dedup();
        v
    };
    let book = crate::callflow::contact_names(db, app.cfg.shared_contacts.on(), &e164s).await?;

    Ok(raw
        .into_iter()
        .map(|r| {
            let (result, ok, detail) = match &r.outcome {
                Outcome::Answered(who) => ("answered", true, name_of(&names, who)),
                Outcome::Elsewhere(who, next) => {
                    let who = name_of(&names, who);
                    let via = next.as_deref().map(|n| names.internal(n)).unwrap_or_default();
                    ("answered elsewhere", true, if via.is_empty() || who.starts_with(&via) { who } else { format!("{who} · {via}") })
                }
                Outcome::Transferred => ("transferred", true, String::new()),
                Outcome::Voicemail => ("voicemail", false, String::new()),
                Outcome::Missed => ("missed", false, String::new()),
            };
            let callback = if ok {
                None
            } else {
                let mut after: Vec<&Back> = r.keys.iter().filter_map(|k| backs.get(k)).flatten().filter(|b| b.at > r.at).collect();
                after.sort_by_key(|b| b.at);
                // the first contact that got through, else the first attempt
                after.iter().find(|b| b.reached).or(after.first()).map(|b| Contact { when: b.when.clone(), who: b.who.clone(), reached: b.reached, inbound: b.inbound })
            };
            // phone book name first, else what the caller sent
            let name = r.num.as_deref().and_then(|n| crate::blocklist::full_number(n, cc)).and_then(|e| book.get(&e).cloned()).unwrap_or(r.sent);
            GroupCall { when: r.when, num: r.num, caller: r.caller, name, result, ok, detail, callback }
        })
        .collect())
}

/// A device ("1020 Tim"), a trunk, or a number dialled on a trunk (a mobile phone of a person:
/// their mobile device, else the number).
fn name_of(names: &Names, who: &str) -> String {
    names.party(who).unwrap_or_else(|| who.to_string())
}

/// Contacts with numbers after `since`, by number key: calls from the PBX's phones (call backs,
/// including click-to-call and driver devices) and calls in that were answered (the caller tried
/// again). Recorded flows first; calls without one (patchbay-web was down) from the CDR.
async fn contacts_since(db: &sqlx::PgPool, names: &Names, cc: &str, since: chrono::DateTime<chrono::Utc>) -> anyhow::Result<HashMap<String, Vec<Back>>> {
    let mut out: HashMap<String, Vec<Back>> = HashMap::new();
    let mut add = |n: &str, b: Back| {
        if let Some(k) = key(n, cc) {
            out.entry(k).or_default().push(b);
        }
    };
    let flows: Vec<(String, chrono::DateTime<chrono::Utc>, String, serde_json::Value)> =
        sqlx::query_as("SELECT linkedid, started_at, to_char(started_at, 'DD.MM.YY HH24:MI'), flow FROM call_flows WHERE started_at > $1")
            .bind(since)
            .fetch_all(db)
            .await?;
    let mut seen = std::collections::HashSet::new();
    for (linkedid, at, when, flow) in flows {
        seen.insert(linkedid);
        let Ok(f) = serde_json::from_value::<Flow>(flow) else { continue };
        let caller = match names.device_owner(&f.origin.ep) {
            Some((ext, person)) => Some(format!("{ext} {person}")),
            None if !f.origin.c2c.is_empty() => Some(names.internal(&f.origin.c2c)),
            None => None,
        };
        match caller {
            // from a phone of the PBX: every number dialled out, and an internal number dialled
            Some(who) => {
                for d in f.dials.iter().filter(|d| d.is_trunk()) {
                    add(&d.to, Back { at, when: when.clone(), who: who.clone(), reached: d.status == "ANSWER", inbound: false });
                }
                if f.origin.exten.len() <= 4 && !f.origin.exten.is_empty() {
                    add(&f.origin.exten, Back { at, when: when.clone(), who, reached: f.answered_by.is_some(), inbound: false });
                }
            }
            // from outside and answered: the caller got someone after all
            None if f.answered_by.is_some() => {
                let who = name_of(names, &answerer(&f));
                for n in [f.origin.num.as_str(), f.origin.name.as_str()].into_iter().filter(|n| dialable(n)) {
                    add(n, Back { at, when: when.clone(), who: who.clone(), reached: true, inbound: true });
                }
            }
            None => {}
        }
    }
    // CDR rows of calls without a flow, from the devices' channels only (index cdr_channel_dev)
    let owners: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT CASE WHEN d.type::text = 'driver' THEN d.driver_dial ELSE 'PJSIP/' || d.sip_username END, u.extension || ' ' || u.display_name
         FROM devices d JOIN users u ON u.id = d.user_id WHERE d.type::text <> 'driver' OR d.driver_dial IS NOT NULL",
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let chans: Vec<&String> = owners.keys().collect();
    let rows: Vec<(String, chrono::DateTime<chrono::Utc>, String, String, String, bool)> = sqlx::query_as(
        "SELECT linkedid, min(calldate), to_char(min(calldate), 'DD.MM.YY HH24:MI'),
                (array_agg(split_part(channel, '-', 1) ORDER BY id))[1], (array_agg(dst ORDER BY id))[1],
                bool_or(disposition = 'ANSWERED' AND COALESCE(dstchannel, '') <> '' AND dstchannel NOT LIKE 'Local/%')
         FROM cdr WHERE calldate > $1 AND split_part(channel, '-', 1) = ANY($2) AND linkedid IS NOT NULL
         GROUP BY linkedid",
    )
    .bind(since)
    .bind(&chans)
    .fetch_all(db)
    .await?;
    for (linkedid, at, when, chan, dst, reached) in rows {
        if seen.contains(&linkedid) {
            continue;
        }
        let who = owners.get(&chan).cloned().unwrap_or(chan);
        add(&dst, Back { at, when, who, reached, inbound: false });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calltrack::{FlowOrigin, FlowStep};

    fn flow(steps: &[(&str, &str, &str)], answered_by: Option<&str>, voicemail: bool) -> Flow {
        Flow {
            linkedid: "1".into(),
            started: 0.0,
            duration_s: 30,
            talk_s: None,
            origin: FlowOrigin { num: "017612345678".into(), ..Default::default() },
            did: None,
            steps: steps
                .iter()
                .map(|(k, n, s)| FlowStep { kind: (*k).into(), number: (*n).into(), state: (*s).into(), fwd: false, dnd: false })
                .collect(),
            dials: vec![],
            voicemail,
            answered_by: answered_by.map(Into::into),
        }
    }

    #[test]
    fn outcomes() {
        let f = flow(&[("group", "5030", "answered")], Some("dev1018"), false);
        assert_eq!(outcome(&f, "5030"), Some(Outcome::Answered("dev1018".into())));
        assert_eq!(outcome(&f, "5020"), None);
        // 5030 passes to 5020, Tobias answers there
        let f = flow(&[("group", "5030", "passed"), ("group", "5020", "answered")], Some("dev1010"), false);
        assert_eq!(outcome(&f, "5030"), Some(Outcome::Elsewhere("dev1010".into(), Some("5020".into()))));
        assert_eq!(outcome(&f, "5020"), Some(Outcome::Answered("dev1010".into())));
        // nobody: mailbox at the end
        let f = flow(&[("group", "5030", "passed"), ("group", "5020", "passed"), ("user", "1018", "passed")], None, true);
        assert_eq!(outcome(&f, "5030"), Some(Outcome::Voicemail));
        // caller hung up while it rang
        let f = flow(&[("group", "5020", "missed")], None, false);
        assert_eq!(outcome(&f, "5020"), Some(Outcome::Missed));
        // answered by 1018 first, then transferred into the group
        let f = flow(&[("user", "1018", "answered"), ("group", "5030", "missed")], Some("dev1018"), false);
        assert_eq!(outcome(&f, "5030"), Some(Outcome::Transferred));
        // a member's mobile over a trunk: the number dialled names it
        let mut f = flow(&[("group", "5020", "answered")], Some("sip-5"), false);
        f.dials = vec![crate::calltrack::FlowDial { ep: "sip-5".into(), to: "017699999999".into(), status: "ANSWER".into(), ..Default::default() }];
        assert_eq!(outcome(&f, "5020"), Some(Outcome::Answered("017699999999".into())));
        // recorded as "missed" while the next group took it (seen at IGX)
        let f = flow(&[("group", "5030", "missed"), ("group", "5020", "answered")], Some("dev1010"), false);
        assert_eq!(outcome(&f, "5030"), Some(Outcome::Elsewhere("dev1010".into(), Some("5020".into()))));
    }

    #[test]
    fn keys() {
        assert_eq!(key("+49 176 12345678", "49"), key("017612345678", "49"));
        assert_eq!(key("1020", "49").as_deref(), Some("1020"));
        assert_eq!(key("", "49"), None);
    }
}
