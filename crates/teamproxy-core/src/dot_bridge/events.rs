//! MCP Events (`gjc.message.created`) subscription store, Standard Webhooks v1 signing,
//! public-IP-pinned callback verification, and event delivery.

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use chrono::{TimeZone, Utc};
use rand::RngCore;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;
use subtle::ConstantTimeEq;
use url::Url;

use crate::byok::hmac_sha256;
use crate::config::now_ms;
use crate::tls::build_rustls_client_config;

pub const EVENT_MESSAGE_CREATED: &str = "gjc.message.created";
pub const TUNNEL_PRINCIPAL: &str = "tunnel:connection";

pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_NOT_FOUND: i64 = -32011;
pub const ERR_FORBIDDEN: i64 = -32012;
pub const ERR_EXHAUSTED: i64 = -32013;
pub const ERR_UNSUPPORTED: i64 = -32014;
pub const ERR_CALLBACK: i64 = -32015;

const SUBS_FILENAME: &str = "subscriptions.json";
const SUBS_LOCK_FILENAME: &str = "subscriptions.lock";
const MAX_SUBSCRIPTIONS: usize = 8;
const DEFAULT_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
const MIN_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_TTL_MS: i64 = 30 * 24 * 3600 * 1000;
const VERIFY_CACHE_MS: i64 = 24 * 3600 * 1000;
const MAX_EVENT_BYTES: usize = 250 * 1024;
const MAX_URL_CHARS: usize = 2048;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = "teamproxy-dot-bridge-events/1.0";

#[derive(Debug, Clone)]
pub struct EventsRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl EventsRpcError {
    pub fn new(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            code,
            message: message.into(),
            data,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSubscription {
    pub id: String,
    pub principal: String,
    pub name: String,
    pub url: String,
    pub secret: String,
    pub created_at_ms: i64,
    pub refreshed_at_ms: i64,
    pub refresh_before_ms: Option<i64>,
    pub last_delivery_at_ms: Option<i64>,
    pub last_error: Option<String>,
    pub delivered: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionsDoc {
    #[serde(default = "doc_version")]
    version: u32,
    #[serde(default)]
    subscriptions: BTreeMap<String, StoredSubscription>,
    #[serde(default)]
    verified_at_ms: BTreeMap<String, i64>,
}

fn doc_version() -> u32 {
    1
}

/// Secret-free public summary of one MCP Events subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionPublicView {
    pub id: String,
    pub name: String,
    pub principal: String,
    pub callback_host: Option<String>,
    pub created_at: String,
    pub refresh_before: Option<String>,
    pub refresh_before_ms: Option<i64>,
    pub expired: bool,
    pub delivered: u64,
    pub last_error: Option<String>,
    pub last_delivery_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryOutcome {
    pub subscription: String,
    pub accepted: bool,
    pub status: Option<u16>,
    pub error: Option<String>,
}

pub fn iso_utc_from_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Extract `SHA-256(_meta["openai/subject"])` as lowercase hex when present.
pub fn subject_hash_from_meta(meta: Option<&Map<String, Value>>) -> Option<String> {
    let raw = meta?.get("openai/subject")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    Some(hex::encode(hasher.finalize()))
}

/// Decode a Standard Webhooks `whsec_<base64>` secret (24..=64 decoded bytes).
pub fn decode_whsec_secret(secret: &str) -> Result<Vec<u8>> {
    if !secret.starts_with("whsec_") || secret.len() > 200 {
        return Err(anyhow!("expected a whsec_ secret"));
    }
    let raw = &secret["whsec_".len()..];
    let pad = (4 - (raw.len() % 4)) % 4;
    let padded = format!("{raw}{}", "=".repeat(pad));
    let key = STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| anyhow!("secret is not valid base64"))?;
    if !(24..=64).contains(&key.len()) {
        return Err(anyhow!("secret must decode to 24-64 bytes"));
    }
    Ok(key)
}

/// Compute a Standard Webhooks v1 signature (`"v1,<base64>"`) over `"{msg_id}.{ts_sec}.{body}"`.
pub fn sign_standard_webhook(
    secret: &str,
    msg_id: &str,
    timestamp_sec: i64,
    body: &[u8],
) -> Result<String> {
    let key = decode_whsec_secret(secret)?;
    let prefix = format!("{msg_id}.{timestamp_sec}.");
    let mut payload = Vec::with_capacity(prefix.len() + body.len());
    payload.extend_from_slice(prefix.as_bytes());
    payload.extend_from_slice(body);
    let mac = hmac_sha256(&key, &payload);
    Ok(format!("v1,{}", STANDARD.encode(mac)))
}

fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_reserved = octets[0] >= 240;
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !is_cgnat
        && !is_benchmark
        && !is_reserved
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_doc = seg0 == 0x2001 && ip.segments()[1] == 0x0db8;
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !is_ula
        && !is_link_local
        && !is_doc
}

/// True only for public globally routable unicast addresses (blocks RFC1918, loopback, link-local,
/// CGNAT, ULA, multicast, and IPv4-mapped private addresses).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_ipv4(v4),
        IpAddr::V6(v6) => is_global_ipv6(v6),
    }
}

pub fn validate_callback_url(raw: &str, allow_loopback: bool) -> Result<Url> {
    if raw.is_empty() || raw.len() > MAX_URL_CHARS {
        return Err(anyhow!("callback URL is missing or too long"));
    }
    if raw.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err(anyhow!(
            "callback URL must not contain whitespace or control characters"
        ));
    }
    let parsed = Url::parse(raw).map_err(|_| anyhow!("callback URL is invalid"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(anyhow!(
            "callback URL must not carry credentials or a fragment"
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(anyhow!("callback URL is missing a host"));
    };
    let is_loopback_host = matches!(host, "127.0.0.1" | "[::1]" | "localhost");
    if parsed.scheme() == "https" {
        if is_loopback_host && !allow_loopback {
            return Err(anyhow!("loopback callback URL is not allowed"));
        }
        return Ok(parsed);
    }
    if allow_loopback && parsed.scheme() == "http" && is_loopback_host {
        return Ok(parsed);
    }
    Err(anyhow!("callback URL must use https"))
}

async fn post_signed_webhook(
    url_str: &str,
    secret: &str,
    msg_id: &str,
    sub_id: &str,
    body: &[u8],
    allow_loopback: bool,
) -> std::result::Result<(u16, Vec<u8>), &'static str> {
    let parsed = validate_callback_url(url_str, allow_loopback).map_err(|_| "invalid_url")?;
    let host = parsed.host_str().ok_or("invalid_url")?.to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);

    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| "connection_refused")?
        .collect();
    if resolved.is_empty() {
        return Err("connection_refused");
    }
    let all_allowed = if allow_loopback && parsed.scheme() == "http" {
        resolved.iter().all(|sa| sa.ip().is_loopback())
    } else {
        resolved
            .iter()
            .all(|sa| is_public_ip(sa.ip()) || (allow_loopback && sa.ip().is_loopback()))
    };
    if !all_allowed {
        return Err("connection_refused");
    }

    let now_sec = now_ms() / 1000;
    let signature =
        sign_standard_webhook(secret, msg_id, now_sec, body).map_err(|_| "invalid_secret")?;

    let tls = build_rustls_client_config(&[b"http/1.1"]);
    let resolve_host = host.trim_start_matches('[').trim_end_matches(']');
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .redirect(Policy::none())
        .timeout(WEBHOOK_TIMEOUT)
        .resolve_to_addrs(resolve_host, &resolved)
        .build()
        .map_err(|_| "tls_error")?;

    let resp = client
        .post(parsed)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .header("webhook-id", msg_id)
        .header("webhook-timestamp", now_sec.to_string())
        .header("webhook-signature", signature)
        .header("X-MCP-Subscription-Id", sub_id)
        .body(body.to_vec())
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "timeout"
            } else {
                "connection_refused"
            }
        })?;

    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map(|b| b.slice(..b.len().min(64 * 1024)).to_vec())
        .unwrap_or_default();
    Ok((status, bytes))
}

fn status_reason(status: u16) -> &'static str {
    if (400..500).contains(&status) {
        "http_4xx"
    } else if status >= 500 {
        "http_5xx"
    } else {
        "challenge_failed"
    }
}

/// MCP Events catalog entry returned by `events/list`.
pub fn events_catalog_json() -> Value {
    json!([{
        "name": EVENT_MESSAGE_CREATED,
        "description": "TeamCodex stored a new coding turn in the local Dot bridge thread. Read it with gjc_receive (and gjc_context for mode tools) and answer with gjc_send(reply_to=seq).",
        "delivery": ["webhook"],
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": false
        },
        "payloadSchema": {
            "type": "object",
            "properties": {
                "seq": { "type": "integer" },
                "kind": { "type": "string", "enum": ["message", "turn"] },
                "request_id": { "type": "string" },
                "role": { "type": "string", "enum": ["default", "task"] },
                "session": { "type": "string" },
                "mode": { "type": "string", "enum": ["agent", "tools"] },
                "tool_choice": { "type": "string" },
                "context": { "type": "object" },
                "text": { "type": "string" },
                "at": { "type": "string" }
            },
            "required": ["seq", "kind", "text", "at"],
            "additionalProperties": false
        }
    }])
}

/// File-locked `subscriptions.json` manager inside `<dot_dir>/spool`.
pub struct SubscriptionStore {
    spool_dir: PathBuf,
    allow_loopback: bool,
}

impl SubscriptionStore {
    pub fn new(spool_dir: PathBuf, allow_loopback: bool) -> Self {
        Self {
            spool_dir,
            allow_loopback,
        }
    }

    fn subs_path(&self) -> PathBuf {
        self.spool_dir.join(SUBS_FILENAME)
    }

    fn with_lock<T>(&self, f: impl FnOnce(&mut SubscriptionsDoc) -> Result<T>) -> Result<T> {
        teamproxy_platform::create_private_dir_all(&self.spool_dir)?;
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.spool_dir.join(SUBS_LOCK_FILENAME))?;
        lock_file.lock()?;
        let mut doc: SubscriptionsDoc = match fs::read_to_string(self.subs_path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => SubscriptionsDoc::default(),
        };
        let out = f(&mut doc)?;
        let mut bytes = serde_json::to_vec_pretty(&doc)?;
        bytes.push(b'\n');
        teamproxy_platform::write_atomic_file(&self.subs_path(), &bytes, true)?;
        Ok(out)
    }

    fn read_doc(&self) -> SubscriptionsDoc {
        fs::read_to_string(self.subs_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn active_subscriptions(&self) -> Vec<StoredSubscription> {
        let now = now_ms();
        let doc = self.read_doc();
        let mut subs: Vec<StoredSubscription> = doc
            .subscriptions
            .into_values()
            .filter(|s| {
                s.name == EVENT_MESSAGE_CREATED
                    && s.refresh_before_ms.is_none_or(|exp| exp > now)
            })
            .collect();
        subs.sort_by(|a, b| {
            b.last_error
                .is_none()
                .cmp(&a.last_error.is_none())
                .then_with(|| b.last_delivery_at_ms.cmp(&a.last_delivery_at_ms))
                .then_with(|| b.refreshed_at_ms.cmp(&a.refreshed_at_ms))
        });
        subs
    }

    pub fn public_views(&self) -> Vec<SubscriptionPublicView> {
        let now = now_ms();
        self.read_doc()
            .subscriptions
            .into_values()
            .map(|s| {
                let principal = match s.principal.strip_prefix("subject:") {
                    Some(h) => format!("subject:{}", &h[..h.len().min(12)]),
                    None => s.principal.clone(),
                };
                let callback_host = Url::parse(&s.url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string));
                let expired = s.refresh_before_ms.is_some_and(|exp| exp <= now);
                SubscriptionPublicView {
                    id: s.id,
                    name: s.name,
                    principal,
                    callback_host,
                    created_at: iso_utc_from_ms(s.created_at_ms),
                    refresh_before: s.refresh_before_ms.map(iso_utc_from_ms),
                    refresh_before_ms: s.refresh_before_ms,
                    expired,
                    delivered: s.delivered,
                    last_error: s.last_error,
                    last_delivery_at: s.last_delivery_at_ms.map(iso_utc_from_ms),
                }
            })
            .collect()
    }

    /// Soonest `refresh_before_ms` among active subscriptions (`None` if no active timed subscription).
    pub fn earliest_active_expiry_ms(&self) -> Option<i64> {
        self.active_subscriptions()
            .into_iter()
            .filter_map(|s| s.refresh_before_ms)
            .min()
    }

    pub async fn handle_rpc(
        &self,
        method: &str,
        params: &Map<String, Value>,
        principal: &str,
    ) -> std::result::Result<Value, EventsRpcError> {
        if method == "events/list" {
            return Ok(json!({ "events": events_catalog_json() }));
        }
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name != EVENT_MESSAGE_CREATED {
            return Err(EventsRpcError::new(
                ERR_NOT_FOUND,
                "Unknown event",
                Some(json!({ "kind": "event" })),
            ));
        }
        if let Some(args) = params.get("arguments") {
            let empty_obj = args.is_null() || args.as_object().is_some_and(Map::is_empty);
            if !empty_obj {
                return Err(EventsRpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("{name} takes no subscription arguments"),
                    None,
                ));
            }
        }
        let delivery = params.get("delivery").and_then(Value::as_object).ok_or_else(|| {
            EventsRpcError::new(ERR_INVALID_PARAMS, "delivery must be an object", None)
        })?;
        let url_str = delivery
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        validate_callback_url(url_str, self.allow_loopback)
            .map_err(|e| EventsRpcError::new(ERR_INVALID_PARAMS, e.to_string(), None))?;

        let mut id_hasher = Sha256::new();
        id_hasher.update(format!("{principal}\0{url_str}\0{name}").as_bytes());
        let sub_id = format!("sub_{}", &hex::encode(id_hasher.finalize())[..24]);

        if method == "events/unsubscribe" {
            let _ = self.with_lock(|doc| {
                doc.subscriptions.remove(&sub_id);
                Ok(())
            });
            return Ok(json!({}));
        }

        if delivery.get("mode").and_then(Value::as_str) != Some("webhook") {
            return Err(EventsRpcError::new(
                ERR_UNSUPPORTED,
                "Only webhook delivery is offered",
                Some(json!({ "feature": "deliveryMode" })),
            ));
        }
        let secret = delivery
            .get("secret")
            .and_then(Value::as_str)
            .unwrap_or_default();
        decode_whsec_secret(secret).map_err(|e| {
            EventsRpcError::new(ERR_INVALID_PARAMS, format!("delivery.secret: {e}"), None)
        })?;

        let now = now_ms();
        let refresh_before_ms = match params.get("ttlMs") {
            None => Some(now + DEFAULT_TTL_MS),
            Some(Value::Null) => None,
            Some(v) => {
                let ttl = v.as_i64().filter(|n| *n > 0).ok_or_else(|| {
                    EventsRpcError::new(
                        ERR_INVALID_PARAMS,
                        "ttlMs must be a positive integer or null",
                        None,
                    )
                })?;
                Some(now + ttl.clamp(MIN_TTL_MS, MAX_TTL_MS))
            }
        };

        let mut vkey_hasher = Sha256::new();
        vkey_hasher.update(format!("{principal}\0{url_str}").as_bytes());
        let verify_key = hex::encode(vkey_hasher.finalize());

        let current_doc = self.read_doc();
        let active_count = current_doc
            .subscriptions
            .iter()
            .filter(|(k, s)| {
                *k != &sub_id && s.refresh_before_ms.is_none_or(|exp| exp > now)
            })
            .count();
        if active_count >= MAX_SUBSCRIPTIONS {
            return Err(EventsRpcError::new(
                ERR_EXHAUSTED,
                "Subscription limit reached",
                Some(json!({ "limit": "subscriptions", "max": MAX_SUBSCRIPTIONS })),
            ));
        }
        let recently_verified = current_doc
            .verified_at_ms
            .get(&verify_key)
            .is_some_and(|ts| now.saturating_sub(*ts) <= VERIFY_CACHE_MS);

        if !recently_verified {
            self.verify_callback(url_str, secret, &sub_id).await?;
        }

        let prev = self
            .with_lock(|doc| {
                doc.subscriptions
                    .retain(|_, s| s.refresh_before_ms.is_none_or(|exp| exp > now));
                doc.verified_at_ms
                    .retain(|_, ts| now.saturating_sub(*ts) <= VERIFY_CACHE_MS);
                if !doc.subscriptions.contains_key(&sub_id)
                    && doc.subscriptions.len() >= MAX_SUBSCRIPTIONS
                {
                    return Err(anyhow!("limit_reached"));
                }
                let old = doc.subscriptions.get(&sub_id).cloned();
                doc.verified_at_ms.insert(verify_key, now);
                doc.subscriptions.insert(
                    sub_id.clone(),
                    StoredSubscription {
                        id: sub_id.clone(),
                        principal: principal.to_string(),
                        name: name.to_string(),
                        url: url_str.to_string(),
                        secret: secret.to_string(),
                        created_at_ms: old.as_ref().map_or(now, |o| o.created_at_ms),
                        refreshed_at_ms: now,
                        refresh_before_ms,
                        last_delivery_at_ms: old.as_ref().and_then(|o| o.last_delivery_at_ms),
                        last_error: old.as_ref().and_then(|o| o.last_error.clone()),
                        delivered: old.as_ref().map_or(0, |o| o.delivered),
                    },
                );
                Ok(old)
            })
            .map_err(|_| {
                EventsRpcError::new(ERR_EXHAUSTED, "Subscription limit reached", None)
            })?;

        let mut res = json!({
            "id": sub_id,
            "refreshBefore": refresh_before_ms.map(iso_utc_from_ms),
            "cursor": Value::Null,
            "truncated": false,
        });
        if let Some(old) = prev {
            res["deliveryStatus"] = json!({
                "active": true,
                "lastError": old.last_error,
                "lastDeliveryAt": old.last_delivery_at_ms.map(iso_utc_from_ms),
            });
        }
        Ok(res)
    }

    async fn verify_callback(
        &self,
        url_str: &str,
        secret: &str,
        sub_id: &str,
    ) -> std::result::Result<(), EventsRpcError> {
        let mut raw_chal = [0u8; 32];
        rand::rng().fill_bytes(&mut raw_chal);
        let challenge = URL_SAFE_NO_PAD.encode(raw_chal);
        let mut raw_mid = [0u8; 12];
        rand::rng().fill_bytes(&mut raw_mid);
        let msg_id = format!("msg_verification_{}", hex::encode(raw_mid));
        let body = serde_json::to_vec(&json!({
            "challenge": challenge,
            "type": "verification",
        }))
        .unwrap_or_default();

        let (status, reply) =
            post_signed_webhook(url_str, secret, &msg_id, sub_id, &body, self.allow_loopback)
                .await
                .map_err(|reason| {
                    EventsRpcError::new(
                        ERR_CALLBACK,
                        "Callback verification failed",
                        Some(json!({ "reason": reason })),
                    )
                })?;
        if !(200..300).contains(&status) {
            return Err(EventsRpcError::new(
                ERR_CALLBACK,
                "Callback verification failed",
                Some(json!({ "reason": status_reason(status) })),
            ));
        }
        let echoed = serde_json::from_slice::<Value>(&reply)
            .ok()
            .and_then(|v| v.get("challenge").and_then(Value::as_str).map(str::to_string));
        let matched = echoed.as_deref().is_some_and(|got| {
            got.len() == challenge.len() && bool::from(got.as_bytes().ct_eq(challenge.as_bytes()))
        });
        if !matched {
            return Err(EventsRpcError::new(
                ERR_CALLBACK,
                "Callback verification failed",
                Some(json!({ "reason": "challenge_failed" })),
            ));
        }
        Ok(())
    }

    /// Deliver `gjc.message.created` to all active subscriptions.
    pub async fn deliver_turn_event(&self, message: &Value, again: u32) -> Vec<DeliveryOutcome> {
        let (event_id, body) = build_bounded_event_body(message, again);
        let subs = self.active_subscriptions();
        let mut outcomes = Vec::with_capacity(subs.len());
        for sub in subs {
            let res = post_signed_webhook(
                &sub.url,
                &sub.secret,
                &event_id,
                &sub.id,
                &body,
                self.allow_loopback,
            )
            .await;
            let outcome = match res {
                Ok((status, _)) if (200..300).contains(&status) => DeliveryOutcome {
                    subscription: sub.id.clone(),
                    accepted: true,
                    status: Some(status),
                    error: None,
                },
                Ok((status, _)) => DeliveryOutcome {
                    subscription: sub.id.clone(),
                    accepted: false,
                    status: Some(status),
                    error: Some(status_reason(status).to_string()),
                },
                Err(reason) => DeliveryOutcome {
                    subscription: sub.id.clone(),
                    accepted: false,
                    status: None,
                    error: Some(reason.to_string()),
                },
            };
            let sub_id = sub.id.clone();
            let recorded = outcome.clone();
            let _ = self.with_lock(|doc| {
                if recorded.status == Some(410) {
                    doc.subscriptions.remove(&sub_id);
                } else if let Some(stored) = doc.subscriptions.get_mut(&sub_id) {
                    if recorded.accepted {
                        stored.last_delivery_at_ms = Some(now_ms());
                        stored.delivered = stored.delivered.saturating_add(1);
                    }
                    stored.last_error = recorded.error.clone();
                }
                Ok(())
            });
            outcomes.push(outcome);
        }
        outcomes
    }
}

fn build_bounded_event_body(message: &Value, again: u32) -> (String, Vec<u8>) {
    let seq = message.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let ts_ms = message
        .get("tsMs")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_ms);
    let mut data = Map::new();
    data.insert("seq".into(), json!(seq));
    data.insert(
        "kind".into(),
        message.get("kind").cloned().unwrap_or_else(|| json!("turn")),
    );
    let orig_text = message
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    data.insert("text".into(), json!(orig_text));
    data.insert(
        "at".into(),
        message
            .get("at")
            .cloned()
            .unwrap_or_else(|| json!(iso_utc_from_ms(ts_ms))),
    );
    for key in [
        "request_id",
        "role",
        "result_schema",
        "session",
        "mode",
        "tool_choice",
        "context",
    ] {
        if let Some(v) = message.get(key) {
            data.insert(key.into(), v.clone());
        }
    }
    let suffix = if again > 0 {
        format!("_r{again}")
    } else {
        String::new()
    };
    let event_id = format!("evt_gjc_{seq}_{ts_ms}{suffix}");
    let make_event = |txt: &str| {
        let mut d = data.clone();
        d.insert("text".into(), json!(txt));
        serde_json::to_vec(&json!({
            "eventId": event_id,
            "name": EVENT_MESSAGE_CREATED,
            "timestamp": iso_utc_from_ms(ts_ms),
            "data": d,
            "cursor": Value::Null,
        }))
        .unwrap_or_default()
    };
    let full = make_event(orig_text);
    if full.len() <= MAX_EVENT_BYTES {
        return (event_id, full);
    }
    let note = format!(
        "\n[... truncated to fit webhook event limit; read full turn via gjc_context(seq={seq}, part=\"new\") or gjc_receive ...]"
    );
    let chars: Vec<char> = orig_text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    let mut best = make_event(&note);
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let prefix: String = chars[..mid].iter().collect();
        let cand = make_event(&format!("{prefix}{note}"));
        if cand.len() <= MAX_EVENT_BYTES {
            best = cand;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    (event_id, best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_filter_blocks_private_loopback_cgnat_link_local_and_ula() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "{blocked} must be blocked");
        }
        for allowed in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "{allowed} must be allowed");
        }
    }

    #[test]
    fn standard_webhooks_signature_validates_whsec_and_formats_v1() {
        let key = [7u8; 32];
        let secret = format!("whsec_{}", STANDARD.encode(key));
        let sig = sign_standard_webhook(&secret, "msg_1", 1_760_000_000, b"{\"ok\":true}").unwrap();
        assert!(sig.starts_with("v1,"), "{sig}");
        assert!(decode_whsec_secret("not_whsec").is_err());
        assert!(decode_whsec_secret(&format!("whsec_{}", STANDARD.encode([1u8; 16]))).is_err());
    }

    #[test]
    fn callback_url_requires_https_unless_loopback_test_mode_is_on() {
        assert!(validate_callback_url("https://callbacks.openai.com/hook", false).is_ok());
        assert!(validate_callback_url("http://callbacks.openai.com/hook", false).is_err());
        assert!(validate_callback_url("https://127.0.0.1:9000/hook", false).is_err());
        assert!(validate_callback_url("http://127.0.0.1:9000/hook", false).is_err());
        assert!(validate_callback_url("http://127.0.0.1:9000/hook", true).is_ok());
    }
}
