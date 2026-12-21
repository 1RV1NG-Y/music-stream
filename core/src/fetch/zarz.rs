//! `ZARZ-HMAC-V1` signed-session client for `https://api.zarz.moe/v2`.
//!
//! Matches Mornye's signed-session protocol (`/bootstrap`, `/challenge`, `/session/exchange`,
//! `/session/refresh`, `/tickets`) using `User-Agent: Mornye/<app_version>` and the
//! `mornye://session-grant` challenge callback (the user completes verification in their browser,
//! taps "Copy link", and pastes it into music-stream without conflicting with Mornye's own URL
//! scheme). Works identically on Linux, Windows, and Android.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use super::{VerifyCallback, check_cancel, hex_lower, hmac_sha256, sha256_hex};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct ZarzScope {
    pub provider_label: String,
    pub base_url: String,
    pub app_version: String,
    pub platform: String,
    pub scheme_label: String,
    pub header_prefix: String,
    pub time_window_seconds: i64,
}

impl ZarzScope {
    fn user_agent(&self) -> String {
        format!("Mornye/{}", self.app_version)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    pub install_id: String,
    pub session_id: String,
    pub session_secret: String,
    pub expires_at: String,
    pub app_version: String,
}

impl SessionRecord {
    fn usable(&self, now_secs: i64) -> bool {
        if self.session_id.trim().is_empty() || self.session_secret.trim().is_empty() {
            return false;
        }
        parse_rfc3339_secs(&self.expires_at).is_none_or(|exp| now_secs < exp)
    }

    fn refresh_due(&self, now_secs: i64) -> bool {
        self.usable(now_secs)
            && parse_rfc3339_secs(&self.expires_at).is_some_and(|exp| exp - now_secs <= 3600)
    }

    fn clear_auth(&mut self) {
        self.session_id.clear();
        self.session_secret.clear();
        self.expires_at.clear();
    }
}

pub struct SignedResponse {
    pub status: u16,
    pub body: String,
    pub retry_after_secs: u64,
}

#[derive(Default)]
struct PendingChallenge {
    expected_state: Option<String>,
    submitted_grant: Option<String>,
}

pub struct ZarzSession {
    client: reqwest::Client,
    path: PathBuf,
    scope: ZarzScope,
    record: Mutex<SessionRecord>,
    pending: Mutex<PendingChallenge>,
    grant_notify: Notify,
    auth_lock: AsyncMutex<()>,
}

impl ZarzSession {
    pub fn new(client: reqwest::Client, path: PathBuf, scope: ZarzScope) -> Self {
        let mut rec: SessionRecord = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if rec.install_id.is_empty() {
            rec.install_id = hex_lower(&rand::random::<[u8; 16]>());
        }
        if !rec.app_version.is_empty() && rec.app_version != scope.app_version {
            rec.clear_auth();
        }
        rec.app_version = scope.app_version.clone();
        Self {
            client,
            path,
            scope,
            record: Mutex::new(rec),
            pending: Mutex::default(),
            grant_notify: Notify::new(),
            auth_lock: AsyncMutex::new(()),
        }
    }

    pub fn has_usable_session(&self) -> bool {
        self.record.lock().unwrap().usable(unix_now_secs())
    }

    pub fn is_awaiting_grant(&self) -> bool {
        self.pending.lock().unwrap().expected_state.is_some()
    }

    /// Submits a pasted callback URL (`mornye://session-grant?...&grant=...`) or raw grant token
    /// to complete an in-flight browser verification challenge.
    pub fn submit_grant(&self, raw: &str) -> Result<bool> {
        let mut pend = self.pending.lock().unwrap();
        let Some(expected_state) = pend.expected_state.as_deref() else {
            return Ok(false);
        };
        let (grant, state) = parse_grant_input(raw)
            .context("That doesn't look like a verification link. Tap \"Copy link\" on the verification page and paste it here.")?;
        if let Some(s) = state.as_deref() {
            if !expected_state.is_empty() && s != expected_state {
                return Ok(false);
            }
        }
        pend.submitted_grant = Some(grant);
        drop(pend);
        self.grant_notify.notify_waiters();
        Ok(true)
    }

    pub fn clear(&self) -> Result<()> {
        let mut rec = self.record.lock().unwrap();
        rec.clear_auth();
        save_record(&self.path, &rec)
    }

    /// Performs a signed request against `api.zarz.moe/v2{path}`.
    /// Bootstraps (and opens browser verification via `on_verify` if challenged) automatically.
    pub async fn signed_fetch(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<SignedResponse> {
        check_cancel(cancel)?;
        let method = method.trim().to_ascii_uppercase();
        let body_str = match body {
            Some(v) => serde_json::to_string(v)?,
            None => String::new(),
        };

        let mut reauthed = false;
        let mut provider_retries = 0u8;

        loop {
            check_cancel(cancel)?;
            self.ensure_session(cancel, on_verify.clone()).await?;
            let rec = self.record.lock().unwrap().clone();

            let resp = self
                .send_signed(&rec, &method, path, &body_str, extra_headers)
                .await?;

            let contract = serde_json::from_str::<Value>(&resp.body).ok();
            let origin = contract_str(&contract, "origin").to_ascii_lowercase();
            let code = contract_str(&contract, "code").to_ascii_uppercase();
            let action = contract_str(&contract, "action").to_ascii_lowercase();
            let retryable = contract
                .as_ref()
                .and_then(|v| v.get("retryable"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let retry_mode = contract_str(&contract, "retry_mode").to_ascii_lowercase();

            if resp.status == 503
                && origin == "provider"
                && code == "PROVIDER_UNAVAILABLE"
                && retryable
                && retry_mode == "same_operation"
                && provider_retries < 2
            {
                provider_retries += 1;
                let wait = resp.retry_after_secs.clamp(1, 30);
                sleep_cancel(Duration::from_secs(wait), cancel).await?;
                continue;
            }

            if !reauthed
                && ((resp.status == 401 && origin == "gateway" && code == "SESSION_INVALID")
                    || (resp.status == 428 && origin == "gateway" && code == "VERIFY_REQUIRED")
                    || (resp.status == 401 && action == "bootstrap_session")
                    || (resp.status == 428 && action == "verify"))
            {
                reauthed = true;
                self.invalidate_if_same(&rec)?;
                continue;
            }

            return Ok(resp);
        }
    }

    /// Mints a one-use download ticket for `provider` (`"qbz"` or `"tid"`).
    pub async fn mint_ticket(
        &self,
        provider: &str,
        resource_type: &str,
        resource_id: &str,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<String> {
        let resource_hash = sha256_hex(
            format!("{provider}:{resource_type}:{}", resource_id.to_lowercase()).as_bytes(),
        );
        let body = json!({
            "capability": "download_ticket",
            "provider": provider,
            "resource_hash": resource_hash,
        });
        let resp = self
            .signed_fetch("POST", "/tickets", Some(&body), &[], cancel, on_verify)
            .await?;
        if resp.status != 200 {
            let detail = extract_error_message(&resp.body);
            bail!(
                "Ticket request failed (HTTP {}){}",
                resp.status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }
        let payload: Value = serde_json::from_str(&resp.body).context("parsing ticket JSON")?;
        let ticket = payload
            .get("ticket_id")
            .or_else(|| payload.get("ticket"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if ticket.is_empty() {
            bail!("Ticket response missing ticket_id");
        }
        Ok(ticket.to_owned())
    }

    fn invalidate_if_same(&self, expected: &SessionRecord) -> Result<()> {
        let mut rec = self.record.lock().unwrap();
        if rec.session_id == expected.session_id {
            rec.clear_auth();
            save_record(&self.path, &rec)?;
        }
        Ok(())
    }

    async fn ensure_session(
        &self,
        cancel: &AtomicBool,
        on_verify: Option<VerifyCallback>,
    ) -> Result<()> {
        let now = unix_now_secs();
        {
            let rec = self.record.lock().unwrap();
            if rec.usable(now) && !rec.refresh_due(now) {
                return Ok(());
            }
        }
        let _guard = self.auth_lock.lock().await;
        check_cancel(cancel)?;
        let now = unix_now_secs();
        let current = self.record.lock().unwrap().clone();
        if current.usable(now) {
            if current.refresh_due(now) {
                if let Err(e) = self.refresh(&current).await {
                    tracing::warn!("signed-session refresh failed ({e:#}); continuing with current session");
                }
            }
            return Ok(());
        }

        // Bootstrap a fresh session (must send `User-Agent: Mornye/<app_version>`).
        let mut url = url::Url::parse(&format!(
            "{}/bootstrap",
            self.scope.base_url.trim_end_matches('/')
        ))?;
        url.query_pairs_mut()
            .append_pair("app_version", &self.scope.app_version)
            .append_pair("install_id", &current.install_id);

        let resp = self
            .client
            .get(url)
            .header("Accept", "application/json")
            .header("User-Agent", self.scope.user_agent())
            .send()
            .await
            .context("contacting download gateway")?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            let detail = extract_error_message(&text);
            bail!(
                "Gateway bootstrap failed (HTTP {}){}",
                status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }

        let val: Value = serde_json::from_str(&text).context("parsing bootstrap JSON")?;
        if let Some(updated) = parse_session_fields(&val) {
            let mut rec = self.record.lock().unwrap();
            rec.session_id = updated.0;
            rec.session_secret = updated.1;
            rec.expires_at = updated.2;
            save_record(&self.path, &rec)?;
            return Ok(());
        }

        // Challenge flow: api.zarz.moe/v2/challenge only populates its callback link for
        // `mornye://session-grant?cb_version=v2grant&state=<state>`. After verifying in the
        // browser, the user taps "Copy link" and pastes it back into music-stream.
        let state = hex_lower(&rand::random::<[u8; 16]>());
        let callback_url = format!("mornye://session-grant?cb_version=v2grant&state={state}");
        let challenge_url = build_challenge_url(&self.scope.base_url, &val, &callback_url, &state)?;
        let Some(cb) = on_verify else {
            bail!("Browser verification required for {} — open verification in Get Music.", self.scope.provider_label);
        };

        {
            let mut pend = self.pending.lock().unwrap();
            pend.expected_state = Some(state.clone());
            pend.submitted_grant = None;
        }
        cb(self.scope.provider_label.clone(), challenge_url);

        let grant = self.wait_for_submitted_grant(cancel).await;
        {
            let mut pend = self.pending.lock().unwrap();
            pend.expected_state = None;
            pend.submitted_grant = None;
        }
        let grant = grant?;
        self.exchange_grant(&current.install_id, &grant).await
    }

    async fn wait_for_submitted_grant(&self, cancel: &AtomicBool) -> Result<String> {
        let deadline = tokio::time::Instant::now() + VERIFY_TIMEOUT;
        loop {
            check_cancel(cancel)?;
            if let Some(grant) = self.pending.lock().unwrap().submitted_grant.take() {
                return Ok(grant);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!("Verification timed out. Retry and paste the link after completing the browser check.");
            }
            let slice = (deadline - now).min(Duration::from_millis(400));
            let _ = tokio::time::timeout(slice, self.grant_notify.notified()).await;
        }
    }

    async fn exchange_grant(&self, install_id: &str, grant: &str) -> Result<()> {
        let url = format!("{}/session/exchange", self.scope.base_url.trim_end_matches('/'));
        let body = json!({
            "grant": grant,
            "install_id": install_id,
            "app_version": self.scope.app_version,
            "platform": self.scope.platform,
        });
        let resp = self
            .client
            .post(&url)
            .header("Accept", "application/json")
            .header("User-Agent", self.scope.user_agent())
            .json(&body)
            .send()
            .await
            .context("exchanging verification grant")?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            let detail = extract_error_message(&text);
            bail!(
                "Verification exchange failed (HTTP {}){}",
                status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }
        let val: Value = serde_json::from_str(&text).context("parsing exchange JSON")?;
        let Some((sid, secret, exp)) = parse_session_fields(&val) else {
            bail!("Verification exchange response missing session fields");
        };
        let mut rec = self.record.lock().unwrap();
        rec.session_id = sid;
        rec.session_secret = secret;
        rec.expires_at = exp;
        save_record(&self.path, &rec)?;
        Ok(())
    }

    async fn refresh(&self, current: &SessionRecord) -> Result<()> {
        let body = json!({ "install_id": current.install_id }).to_string();
        let resp = self
            .send_signed(current, "POST", "/session/refresh", &body, &[])
            .await?;
        if !(200..300).contains(&resp.status) {
            bail!("HTTP {}", resp.status);
        }
        let val: Value = serde_json::from_str(&resp.body)?;
        if let Some((sid, secret, exp)) = parse_session_fields(&val) {
            let mut rec = self.record.lock().unwrap();
            if rec.session_id == current.session_id {
                rec.session_id = sid;
                rec.session_secret = secret;
                rec.expires_at = exp;
                save_record(&self.path, &rec)?;
            }
        }
        Ok(())
    }

    async fn send_signed(
        &self,
        rec: &SessionRecord,
        method: &str,
        path: &str,
        body: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<SignedResponse> {
        let full_url = resolve_endpoint(&self.scope.base_url, path)?;
        let nonce = hex_lower(&rand::random::<[u8; 12]>());
        let now_nanos = unix_now_nanos();
        let headers = build_signed_headers(
            &self.scope,
            rec,
            method,
            &full_url,
            body.as_bytes(),
            now_nanos,
            &nonce,
        )?;

        let mut req = self
            .client
            .request(reqwest::Method::from_bytes(method.as_bytes())?, &full_url)
            .header("Accept", "application/json")
            .header("User-Agent", self.scope.user_agent());
        if !body.is_empty() {
            req = req.header("Content-Type", "application/json").body(body.to_owned());
        }
        for (k, v) in headers {
            req = req.header(&k, &v);
        }
        for &(k, v) in extra_headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.with_context(|| format!("requesting {path}"))?;
        let status = resp.status().as_u16();
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let text = resp.text().await.unwrap_or_default();
        Ok(SignedResponse {
            status,
            body: text,
            retry_after_secs,
        })
    }
}

/// Builds the `ZARZ-HMAC-V1` headers matching Mornye's `signed_session/protocol.rs`.
pub fn build_signed_headers(
    scope: &ZarzScope,
    rec: &SessionRecord,
    method: &str,
    full_url: &str,
    body: &[u8],
    now_nanos: i128,
    nonce: &str,
) -> Result<BTreeMap<String, String>> {
    let parsed = url::Url::parse(full_url).context("invalid signed URL")?;
    let dt = OffsetDateTime::from_unix_timestamp_nanos(now_nanos)
        .map_err(|e| anyhow::anyhow!("clock timestamp: {e}"))?;
    let timestamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.millisecond()
    );
    let body_hash = sha256_hex(body);
    let window = dt.unix_timestamp() / scope.time_window_seconds.max(1);
    let rolling = URL_SAFE_NO_PAD.encode(hmac_sha256(
        rec.session_secret.as_bytes(),
        format!("{window}:{}", rec.session_id).as_bytes(),
    ));
    let signing = [
        scope.scheme_label.as_str(),
        method,
        parsed.path(),
        "",
        &body_hash,
        &timestamp,
        nonce,
        &rec.session_id,
        &scope.app_version,
        &scope.platform,
    ]
    .join("\n");
    let signature = URL_SAFE_NO_PAD.encode(hmac_sha256(rolling.as_bytes(), signing.as_bytes()));

    let mut out = BTreeMap::new();
    for (suffix, val) in [
        ("Session", rec.session_id.clone()),
        ("Timestamp", timestamp),
        ("Nonce", nonce.to_owned()),
        ("Body-SHA256", body_hash),
        ("Signature", signature),
        ("App-Version", scope.app_version.clone()),
        ("Platform", scope.platform.clone()),
    ] {
        out.insert(format!("{}{suffix}", scope.header_prefix), val);
    }
    Ok(out)
}

fn resolve_endpoint(base_url: &str, path: &str) -> Result<String> {
    let trimmed = path.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Ok(trimmed.to_owned());
    }
    Ok(format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        trimmed.trim_start_matches('/')
    ))
}

fn build_challenge_url(base_url: &str, val: &Value, callback_url: &str, state: &str) -> Result<String> {
    let raw = val
        .get("auth_url")
        .or_else(|| val.get("challenge_url"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !raw.is_empty() {
        let mut parsed = url::Url::parse(raw).context("parsing challenge URL")?;
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != "cb" && k != "state")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        parsed.set_query(None);
        {
            let mut qp = parsed.query_pairs_mut();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
            qp.append_pair("cb", callback_url);
            qp.append_pair("state", state);
        }
        return Ok(parsed.into());
    }
    let id = val
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if id.is_empty() {
        bail!("Gateway bootstrap returned neither a session nor a verification challenge");
    }
    let mut parsed = url::Url::parse(&format!("{}/challenge", base_url.trim_end_matches('/')))?;
    parsed
        .query_pairs_mut()
        .append_pair("id", id)
        .append_pair("cb", callback_url);
    Ok(parsed.into())
}

/// Parses either a pasted callback URL (`mornye://session-grant?cb_version=v2grant&state=...&grant=...`,
/// including nested `cb=` wrappers) or a bare grant token (`grt_...`).
pub fn parse_grant_input(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let mut grant = None;
        let mut state = None;
        let mut nested_cb = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "grant" | "code" if !v.trim().is_empty() => grant = Some(v.trim().to_owned()),
                "state" if !v.trim().is_empty() => state = Some(v.trim().to_owned()),
                "cb" if !v.trim().is_empty() => nested_cb = Some(v.trim().to_owned()),
                _ => {}
            }
        }
        if let Some(g) = grant {
            return Some((g, state));
        }
        if let Some(cb) = nested_cb {
            if let Some(res) = parse_grant_input(&cb) {
                return Some(res);
            }
        }
    }
    // Fallback: extract `grant=` query param from partial pasted text.
    if let Some(idx) = trimmed.find("grant=").or_else(|| trimmed.find("code=")) {
        let after = &trimmed[idx..];
        let val = after
            .split_once('=')?
            .1
            .split(['&', '#', ' ', '\n', '\r'])
            .next()?
            .trim();
        if !val.is_empty() {
            let state = trimmed
                .find("state=")
                .and_then(|s| trimmed[s + 6..].split(['&', '#', ' ', '\n', '\r']).next())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            return Some((val.to_owned(), state));
        }
    }
    // Bare grant token without URL wrapper.
    if !trimmed.contains("://") && !trimmed.contains(char::is_whitespace) && trimmed.len() >= 12 {
        return Some((trimmed.to_owned(), None));
    }
    None
}

fn parse_session_fields(val: &Value) -> Option<(String, String, String)> {
    let sid = case_str(val, "session_id")?;
    let secret = case_str(val, "session_secret")?;
    let exp = case_str(val, "expires_at")?;
    Some((sid, secret, exp))
}

fn case_str(val: &Value, name: &str) -> Option<String> {
    let obj = val.as_object()?;
    for (k, v) in obj {
        if k.eq_ignore_ascii_case(name) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_owned());
            }
        }
    }
    None
}

fn contract_str(val: &Option<Value>, key: &str) -> String {
    val.as_ref().and_then(|v| case_str(v, key)).unwrap_or_default()
}

pub(crate) fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        for k in ["error", "detail", "message"] {
            if let Some(s) = v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_owned();
            }
        }
    }
    let trimmed = body.trim();
    if trimmed.len() > 160 {
        format!("{}…", &trimmed[..160])
    } else {
        trimmed.to_owned()
    }
}

fn save_record(path: &PathBuf, rec: &SessionRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(rec)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn unix_now_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

fn parse_rfc3339_secs(raw: &str) -> Option<i64> {
    OffsetDateTime::parse(raw.trim(), &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp())
}

pub(crate) async fn sleep_cancel(dur: Duration, cancel: &AtomicBool) -> Result<()> {
    let end = tokio::time::Instant::now() + dur;
    while tokio::time::Instant::now() < end {
        if cancel.load(Ordering::Acquire) {
            bail!("Cancelled.");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_headers_match_mornye_protocol() {
        let scope = ZarzScope {
            provider_label: "Qobuz".into(),
            base_url: "https://api.zarz.moe/v2".into(),
            app_version: "qobuz-web@1.2.21".into(),
            platform: "extension".into(),
            scheme_label: "ZARZ-HMAC-V1".into(),
            header_prefix: "X-Zarz-".into(),
            time_window_seconds: 300,
        };
        let rec = SessionRecord {
            install_id: "inst".into(),
            session_id: "sess-1".into(),
            session_secret: "secret-abc".into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            app_version: "qobuz-web@1.2.21".into(),
        };
        let ts_nanos: i128 = 1_767_225_600_i128 * 1_000_000_000;
        let headers = build_signed_headers(
            &scope,
            &rec,
            "POST",
            "https://api.zarz.moe/v2/tickets?foo=bar",
            b"{}",
            ts_nanos,
            "nonce123",
        )
        .unwrap();
        assert_eq!(headers["X-Zarz-Session"], "sess-1");
        assert_eq!(headers["X-Zarz-Timestamp"], "2026-01-01T00:00:00.000Z");
        assert_eq!(headers["X-Zarz-Nonce"], "nonce123");
        assert_eq!(headers["X-Zarz-App-Version"], "qobuz-web@1.2.21");
        assert_eq!(headers["X-Zarz-Platform"], "extension");
        assert_eq!(headers["X-Zarz-Body-SHA256"], sha256_hex(b"{}"));
        assert!(!headers["X-Zarz-Signature"].is_empty());
    }

    #[test]
    fn parses_pasted_mornye_grant_callback() {
        let link = "mornye://session-grant?cb_version=v2grant&state=abc123&grant=grt_xyz987654321";
        assert_eq!(
            parse_grant_input(link),
            Some(("grt_xyz987654321".into(), Some("abc123".into())))
        );
        assert_eq!(
            parse_grant_input("grt_xyz987654321"),
            Some(("grt_xyz987654321".into(), None))
        );
    }
}
