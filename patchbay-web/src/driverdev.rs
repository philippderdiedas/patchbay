// SPDX-License-Identifier: GPL-3.0-or-later
//! Devices behind other channel drivers than Patchbay's PJSIP ("driver devices": SCCP, DAHDI,
//! Unistim …, devices.type = 'driver', migration 0016). Patchbay dials one by its dial string
//! (devices.driver_dial, e.g. SCCP/1000) and recognises its channels by name: the dial string, "-"
//! and the driver's call id ("SCCP/1000-0000001a"). The site configures and loads the driver itself.
//!
//! One place for "channel name -> device key" (calltrack, companion, callflow) and "is the device
//! online" (PJSIP: registered contact; driver devices: DEVICE_STATE).

use std::{collections::HashMap, sync::RwLock, time::Duration};

use sqlx::PgPool;

use crate::ami;

/// lower-case driver dial string -> (device key (sip_username), dial string as stored) of the active
/// driver devices; channel names are matched without regard to case (the resource keeps its case
/// for DEVICE_STATE)
static DIALS: RwLock<Option<HashMap<String, (String, String)>>> = RwLock::new(None);

/// Reloads the driver devices (start, every minute, after saving or deleting a device).
pub async fn refresh(db: &PgPool) {
    match sqlx::query_as::<_, (String, String)>("SELECT dial, sip_username FROM active_devices WHERE type::text = 'driver'")
        .fetch_all(db)
        .await
    {
        Ok(rows) => *DIALS.write().unwrap() = Some(rows.into_iter().map(|(d, k)| (d.to_ascii_lowercase(), (k, d))).collect()),
        Err(e) => tracing::warn!("driver devices: {e:#}"),
    }
}

pub fn spawn(db: PgPool) {
    tokio::spawn(async move {
        loop {
            refresh(&db).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Drivers that cannot be a device's (same list as the database check, 0016): their channels are
/// created by others or by Patchbay itself (trunks, Local legs, media channels).
const BLOCKED: &[&str] = &[
    "pjsip", "sip", "iax2", "local", "message", "audiosocket", "websocket", "unicastrtp", "multicastrtp", "announcer",
    "cbann", "cbrec", "bridge", "recorder", "console", "surrogate", "snoop", "motif",
];

/// Checks a driver device's dial string ("SCCP/1000"): technology/resource, no "-", not a blocked
/// driver. Returns it trimmed.
pub fn check_dial(s: &str) -> Result<String, String> {
    let s = s.trim();
    let Some((tech, res)) = s.split_once('/') else { return Err("Dial string: technology/resource, e.g. SCCP/1000.".into()) };
    let tech_ok = !tech.is_empty()
        && tech.len() <= 20
        && tech.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && tech.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    // no "/" in the resource: the channel would be named differently (DAHDI/g1 dials a group, its
    // channels are DAHDI/<n>-…), so the device's calls would never be recognised
    let res_ok = !res.is_empty() && res.len() <= 60 && res.chars().all(|c| c.is_ascii_alphanumeric() || "_.:@+".contains(c));
    if !tech_ok || !res_ok {
        return Err("Dial string: technology/resource with letters, digits and _ . : @ + only (no “-” or “/” in the resource), e.g. SCCP/1000.".into());
    }
    let lower = tech.to_ascii_lowercase();
    if BLOCKED.contains(&lower.as_str()) {
        return Err(format!("{tech} cannot be used for a driver device: its channels belong to trunks or to the PBX itself."));
    }
    // the usual spelling of known drivers (their channel names): sccp/1000 -> SCCP/1000
    let tech = match lower.as_str() {
        "sccp" => "SCCP",
        "dahdi" => "DAHDI",
        "ustm" => "USTM",
        "mgcp" => "MGCP",
        "ooh323" => "OOH323",
        "dongle" => "Dongle",
        "skinny" => "Skinny",
        _ => tech,
    };
    Ok(format!("{tech}/{res}"))
}

/// Device key of a device channel: "PJSIP/abc123-0000002a" -> "abc123", "SCCP/1000-0000001a" -> the
/// key of the driver device SCCP/1000. Trunks (PJSIP/sip-5-…, IAX2/…) and Local channels: the PJSIP
/// endpoint name as before (callers check it against the devices), None for everything else.
pub fn key_of_channel(chan: &str) -> Option<String> {
    if let Some(rest) = chan.strip_prefix("PJSIP/") {
        return Some(rest.rsplit_once('-').map(|(e, _)| e).unwrap_or(rest).to_string());
    }
    let (base, _) = chan.split_once('-')?;
    DIALS.read().unwrap().as_ref()?.get(&base.to_ascii_lowercase()).map(|(k, _)| k.clone())
}

/// Asterisk device state of a dial string ("NOT_INUSE", "INUSE", "RINGING", "UNAVAILABLE", …).
pub async fn device_state(dial: &str) -> Option<String> {
    let r = ami::action(&[("Action", "Getvar"), ("Variable", &format!("DEVICE_STATE({dial})"))]).await.ok()?;
    r.get("Value").cloned().filter(|v| !v.is_empty())
}

/// Driver device online: its driver knows it and it is not unavailable.
pub fn state_online(state: &str) -> bool {
    !matches!(state, "UNAVAILABLE" | "INVALID" | "UNKNOWN" | "")
}

/// Is the device reachable now? PJSIP: a registered contact; driver devices: DEVICE_STATE.
pub async fn online(dial: &str) -> bool {
    match dial.strip_prefix("PJSIP/") {
        Some(sip) => ami::is_registered(sip).await.unwrap_or(false),
        None => device_state(dial).await.is_some_and(|s| state_online(&s)),
    }
}

/// Keys of all reachable devices: registered PJSIP contacts and driver devices that are online.
pub async fn reachable_keys() -> std::collections::HashSet<String> {
    let mut keys: std::collections::HashSet<String> = ami::contacts().await.map(|m| m.into_keys().collect()).unwrap_or_default();
    keys.extend(online_map().await.into_iter().filter(|(_, on)| *on).map(|(k, _)| k));
    keys
}

/// States of all driver devices: key -> online (for device lists and monitoring).
pub async fn online_map() -> HashMap<String, bool> {
    let dials: Vec<(String, String)> = DIALS.read().unwrap().as_ref().map(|m| m.values().map(|(k, d)| (d.clone(), k.clone())).collect()).unwrap_or_default();
    let mut out = HashMap::new();
    for (dial, key) in dials {
        let on = device_state(&dial).await.is_some_and(|s| state_online(&s));
        out.insert(key, on);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_strings() {
        assert_eq!(check_dial(" SCCP/1000 ").as_deref(), Ok("SCCP/1000"));
        assert_eq!(check_dial("sccp/1000").as_deref(), Ok("SCCP/1000"));
        assert!(check_dial("DAHDI/g1/0451").is_err());
        assert!(check_dial("DAHDI/1").is_ok());
        assert!(check_dial("Dongle/gsm0").is_ok());
        for bad in ["PJSIP/sipgate", "pjsip/x", "IAX2/site100", "Local/1@x", "SCCP/10-00", "SCCP", "/1000", "SCCP/", "SCCP/a b", "1CCP/1"] {
            assert!(check_dial(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keys_of_channels() {
        *DIALS.write().unwrap() = Some(HashMap::from([("sccp/1000".to_string(), ("k3h2x9a1q7zz".to_string(), "SCCP/1000".to_string()))]));
        assert_eq!(key_of_channel("PJSIP/dev1010a-0000002a").as_deref(), Some("dev1010a"));
        assert_eq!(key_of_channel("PJSIP/sip-6-0000002a").as_deref(), Some("sip-6"));
        assert_eq!(key_of_channel("SCCP/1000-0000001a").as_deref(), Some("k3h2x9a1q7zz"));
        assert_eq!(key_of_channel("SCCP/1001-0000001a"), None);
        assert_eq!(key_of_channel("IAX2/site100-12"), None);
        assert_eq!(key_of_channel("Local/1010@group-member-00000001;2"), None);
    }
}
