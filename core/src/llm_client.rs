use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::Rng;
use regex::{Captures, Regex};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::RETRY_AFTER;
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::{is_loopback_host, Config};
use crate::redact::redact;
use crate::{CoreError, Result};

const DEFAULT_BASE_BACKOFF_MS: u64 = 1000;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);

static UNTRUSTED_TAG_RE: OnceLock<Regex> = OnceLock::new();

fn untrusted_tag_regex() -> &'static Regex {
    UNTRUSTED_TAG_RE.get_or_init(|| {
        // Static literal validated by unit and integration tests.
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)<\s*/?\s*untrusted_data\b[^>]*>")
            .expect("static untrusted_data regex must compile")
    })
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    pub untrusted: bool,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            untrusted: false,
        }
    }

    pub fn user_untrusted(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            untrusted: true,
        }
    }

    pub fn user_direct(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            untrusted: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmCompletion<T> {
    pub parsed: T,
    pub redacted_count: usize,
    pub attempts: usize,
    pub est_tokens: usize,
}

#[derive(Debug, Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage>,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    response_format: ResponseFormat<'a>,
}

#[derive(Debug, Serialize)]
struct WireMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatUsage {
    #[serde(default)]
    total_tokens: usize,
    #[serde(default)]
    prompt_tokens: usize,
    #[serde(default)]
    completion_tokens: usize,
}

fn resolve_usage_tokens(
    usage: Option<&ChatUsage>,
    prompt_bytes: usize,
    response_bytes: usize,
) -> usize {
    if let Some(u) = usage {
        if u.total_tokens > 0 {
            return u.total_tokens;
        }
        let summed = u.prompt_tokens.saturating_add(u.completion_tokens);
        if summed > 0 {
            return summed;
        }
    }
    prompt_bytes.saturating_add(response_bytes) / 4
}

pub fn wrap_untrusted_data(raw: &str) -> (String, usize) {
    let red = redact(raw);
    let safe = untrusted_tag_regex().replace_all(&red.text, |caps: &Captures<'_>| {
        let matched = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
        let inner = matched
            .strip_prefix('<')
            .unwrap_or(matched)
            .strip_suffix('>')
            .unwrap_or(matched);
        format!("&lt;{inner}&gt;")
    });
    (
        format!("<untrusted_data>\n{safe}\n</untrusted_data>"),
        red.total_replacements,
    )
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    if v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_unspecified()
    {
        return false;
    }
    // 0.0.0.0/8 ("this" network)
    if o[0] == 0 {
        return false;
    }
    // 100.64.0.0/10 (CGNAT)
    if o[0] == 100 && (o[1] & 0xC0) == 64 {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments)
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return false;
    }
    // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 (TEST-NET)
    if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        return false;
    }
    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // 240.0.0.0/4 (reserved)
    if o[0] >= 240 {
        return false;
    }
    true
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let segs = v6.segments();
    // Explicit ::ffff:0:0/96 guard
    if segs[0..5] == [0, 0, 0, 0, 0] && segs[5] == 0xffff {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_public_ipv4(v4);
    }
    // ::ffff:0:0:0/96 (IPv4-translated, RFC 2765)
    if segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0 {
        return false;
    }
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return false;
    }
    // ::/96 (deprecated IPv4-compatible addresses)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        return false;
    }
    // fc00::/7 (unique local)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 (link-local)
    if (segs[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // fec0::/10 (deprecated site-local)
    if (segs[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // 64:ff9b::/96 (NAT64 well-known prefix, RFC 6052)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        return false;
    }
    // 64:ff9b:1::/48 (NAT64 local-use prefix, RFC 8215)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
        return false;
    }
    // 100::/64 (discard-only, RFC 6666)
    if segs[0] == 0x0100 && segs[1..4] == [0, 0, 0] {
        return false;
    }
    // 2002::/16 (6to4, RFC 3056)
    if segs[0] == 0x2002 {
        return false;
    }
    // 2001:0::/32 (Teredo, RFC 4380)
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        return false;
    }
    // 2001:2::/48 (benchmarking, RFC 5180)
    if segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000 {
        return false;
    }
    // 2001:10::/28 and 2001:20::/28 (ORCHID / ORCHIDv2, RFC 4843 / RFC 7343)
    if segs[0] == 0x2001 && ((segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020) {
        return false;
    }
    // 2001:db8::/32 (documentation, RFC 3849)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    true
}

pub fn is_ip_allowed(ip: IpAddr, allow_strict_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if allow_strict_loopback && v4 == Ipv4Addr::LOCALHOST {
                return true;
            }
            is_public_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            // IPv4-mapped ::ffff:0:0/96 mapping to any non-public IP is NEVER allowed,
            // even when allow_insecure_local_test is true.
            if v6.to_ipv4_mapped().is_some() {
                return is_public_ipv6(v6);
            }
            if allow_strict_loopback && v6 == Ipv6Addr::LOCALHOST {
                return true;
            }
            is_public_ipv6(v6)
        }
    }
}

pub fn sanitize_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return redact(parsed.as_str()).text;
    }
    redact(trimmed).text
}

pub fn same_url_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (Url::parse(a.trim()), Url::parse(b.trim())) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

pub fn validate_endpoint_url(url_str: &str, allow_insecure_local_test: bool) -> Result<Url> {
    let parsed = Url::parse(url_str)
        .map_err(|e| CoreError::SsrfBlocked(format!("invalid LLM endpoint URL: {e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CoreError::SsrfBlocked(
            "LLM endpoint URL must not contain userinfo credentials".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CoreError::SsrfBlocked(
            "LLM endpoint URL must not contain query or fragment".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| CoreError::SsrfBlocked("LLM endpoint URL missing host".into()))?;
    let host_is_loopback = is_loopback_host(host);

    match parsed.scheme() {
        "https" => {}
        "http" if allow_insecure_local_test && host_is_loopback => {}
        other => {
            return Err(CoreError::SsrfBlocked(format!(
                "scheme '{other}' is blocked for host '{host}'"
            )));
        }
    }

    if host_is_loopback && !allow_insecure_local_test {
        return Err(CoreError::SsrfBlocked(format!(
            "loopback host '{host}' is blocked by SSRF policy"
        )));
    }

    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = IpAddr::from_str(trimmed) {
        if !is_ip_allowed(ip, allow_insecure_local_test && host_is_loopback) {
            return Err(CoreError::SsrfBlocked(format!(
                "IP address {ip} is blocked by SSRF policy"
            )));
        }
    }

    Ok(parsed)
}

#[derive(Debug, Clone)]
struct PinningResolver {
    allow_insecure_local_test: bool,
}

impl Resolve for PinningResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_insecure_local_test = self.allow_insecure_local_test;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let host_is_loopback = is_loopback_host(&host);
            let allow_strict_loopback = allow_insecure_local_test && host_is_loopback;

            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();

            if resolved.is_empty() {
                return Err(Box::new(CoreError::SsrfBlocked(format!(
                    "DNS returned zero addresses for {host}"
                )))
                    as Box<dyn std::error::Error + Send + Sync>);
            }

            for addr in &resolved {
                if !is_ip_allowed(addr.ip(), allow_strict_loopback) {
                    return Err(Box::new(CoreError::SsrfBlocked(format!(
                        "resolved IP {} for {} is blocked by SSRF policy",
                        addr.ip(),
                        host
                    )))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }

            let addrs: Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

fn extract_ssrf_error(err: &reqwest::Error) -> Option<String> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(CoreError::SsrfBlocked(reason)) = e.downcast_ref::<CoreError>() {
            return Some(reason.clone());
        }
        cur = e.source();
    }
    let msg = err.to_string();
    if msg.contains("SSRF") || msg.contains("blocked by SSRF") {
        return Some(msg);
    }
    None
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    if let Ok(target) = DateTime::parse_from_rfc2822(raw) {
        let delta = target.with_timezone(&Utc) - Utc::now();
        let secs = delta.num_seconds();
        if secs <= 0 {
            return Some(Duration::ZERO);
        }
        return u64::try_from(secs)
            .ok()
            .map(|s| Duration::from_secs(s).min(MAX_RETRY_AFTER));
    }
    None
}

pub struct LlmClient {
    http: reqwest::Client,
    endpoint_url: Url,
    models_url: Url,
    api_key: SecretString,
    default_model: String,
    daily_call_cap: u32,
    monthly_call_cap: u32,
    max_response_bytes: usize,
    max_tokens: Option<u32>,
    base_backoff_ms: u64,
    redact_outbound: bool,
    allow_insecure_local_test: bool,
}

impl LlmClient {
    pub fn new(config: &Config, api_key: SecretString) -> Result<Self> {
        let resolver = Arc::new(PinningResolver {
            allow_insecure_local_test: config.llm.allow_insecure_local_test,
        });
        Self::new_with_resolver(config, api_key, resolver)
    }

    pub fn new_for_probe(config: &Config, api_key: Option<SecretString>) -> Result<Self> {
        Self::new(
            config,
            api_key.unwrap_or_else(|| SecretString::new(String::new())),
        )
    }

    /// Build a production `LlmClient` from an optional Keychain key.
    /// Remote endpoints strictly require a non-empty key (fail-closed);
    /// keyless mode is allowed ONLY for explicit loopback gateways when
    /// `allow_insecure_local_test` is enabled.
    pub fn from_optional_key(config: &Config, api_key: Option<SecretString>) -> Option<Self> {
        if let Some(key) = api_key {
            if !key.expose_secret().trim().is_empty() {
                return Self::new(config, key).ok();
            }
        }
        if config.llm.allow_insecure_local_test {
            let is_loopback = Url::parse(config.llm.base_url.trim())
                .ok()
                .and_then(|u| u.host_str().map(is_loopback_host))
                .unwrap_or(false);
            if is_loopback {
                return Self::new(config, SecretString::new(String::new())).ok();
            }
        }
        None
    }

    fn new_with_resolver<R: Resolve + 'static>(
        config: &Config,
        api_key: SecretString,
        resolver: Arc<R>,
    ) -> Result<Self> {
        let raw_base = config.llm.base_url.trim_end_matches('/');
        let chat_url = if raw_base.ends_with("/chat/completions") {
            raw_base.to_owned()
        } else {
            format!("{raw_base}/chat/completions")
        };
        let endpoint_url = validate_endpoint_url(&chat_url, config.llm.allow_insecure_local_test)?;

        let models_root = raw_base
            .strip_suffix("/chat/completions")
            .unwrap_or(raw_base)
            .trim_end_matches('/');
        let models_str = if models_root.ends_with("/models") {
            models_root.to_owned()
        } else {
            format!("{models_root}/models")
        };
        let models_url = validate_endpoint_url(&models_str, config.llm.allow_insecure_local_test)?;

        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .dns_resolver(resolver)
            .timeout(Duration::from_secs(config.llm.timeout_sec.max(1)))
            .build()
            .map_err(|e| CoreError::Llm(format!("failed to build reqwest client: {e}")))?;

        Ok(Self {
            http,
            endpoint_url,
            models_url,
            api_key,
            default_model: config.llm.default_model.clone(),
            daily_call_cap: config.llm.daily_call_cap,
            monthly_call_cap: config.llm.monthly_call_cap,
            max_response_bytes: config.llm.max_response_bytes.max(1024),
            max_tokens: if config.llm.max_output_tokens == 0 {
                None
            } else {
                Some(config.llm.max_output_tokens)
            },
            base_backoff_ms: DEFAULT_BASE_BACKOFF_MS,
            redact_outbound: config.global.redact_outbound,
            allow_insecure_local_test: config.llm.allow_insecure_local_test,
        })
    }

    /// Lightweight read-only `GET <base_url>/models` connectivity probe inheriting
    /// `PinningResolver`, `.no_proxy()`, `Policy::none()`, and timeout invariants.
    pub async fn probe_models(&self) -> Result<u16> {
        validate_endpoint_url(self.models_url.as_str(), self.allow_insecure_local_test)?;
        let mut req = self.http.get(self.models_url.clone());
        let secret = self.api_key.expose_secret().trim();
        if !secret.is_empty() {
            req = req.bearer_auth(secret);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_redirection() {
                    return Err(CoreError::SsrfBlocked(format!(
                        "HTTP redirect {status} blocked"
                    )));
                }
                Ok(status.as_u16())
            }
            Err(err) => {
                if let Some(reason) = extract_ssrf_error(&err) {
                    return Err(CoreError::SsrfBlocked(reason));
                }
                Err(CoreError::Llm(format!(
                    "LLM connectivity probe failed: {}",
                    redact(&err.to_string()).text
                )))
            }
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = if max_tokens == 0 {
            None
        } else {
            Some(max_tokens)
        };
        self
    }

    pub fn with_base_backoff_ms(mut self, base_backoff_ms: u64) -> Self {
        self.base_backoff_ms = base_backoff_ms;
        self
    }

    pub async fn chat_json<T: DeserializeOwned>(
        &self,
        usage_counts: (u32, u32),
        model_override: Option<&str>,
        messages: &[ChatMessage],
    ) -> Result<LlmCompletion<T>> {
        if !self.redact_outbound {
            return Err(CoreError::Redact(
                "redact_outbound must be true before calling LLM".into(),
            ));
        }
        validate_endpoint_url(self.endpoint_url.as_str(), self.allow_insecure_local_test)?;

        let (daily_used, monthly_used) = usage_counts;
        if self.daily_call_cap == 0 || daily_used >= self.daily_call_cap {
            return Err(CoreError::CircuitBreakerOpen(format!(
                "daily LLM cap reached ({daily_used}/{})",
                self.daily_call_cap
            )));
        }
        if self.monthly_call_cap == 0 || monthly_used >= self.monthly_call_cap {
            return Err(CoreError::CircuitBreakerOpen(format!(
                "monthly LLM cap reached ({monthly_used}/{})",
                self.monthly_call_cap
            )));
        }

        let mut total_redacted = 0usize;
        let mut wire_messages = Vec::with_capacity(messages.len());
        for m in messages {
            let (content, count) = if m.untrusted {
                wrap_untrusted_data(&m.content)
            } else {
                let red = redact(&m.content);
                (red.text, red.total_replacements)
            };
            total_redacted += count;
            wire_messages.push(WireMessage {
                role: m.role.clone(),
                content,
            });
        }

        let model = model_override
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(self.default_model.as_str());

        let payload = ChatCompletionsRequest {
            model,
            messages: wire_messages,
            temperature: 0.1,
            max_tokens: self.max_tokens,
            response_format: ResponseFormat {
                kind: "json_object",
            },
        };

        let prompt_bytes: usize = payload.messages.iter().map(|m| m.content.len()).sum();

        const MAX_RETRIES: usize = 3;
        let mut attempts = 0usize;

        loop {
            attempts += 1;
            let mut req = self.http.post(self.endpoint_url.clone()).json(&payload);
            let secret = self.api_key.expose_secret().trim();
            if !secret.is_empty() {
                req = req.bearer_auth(secret);
            }
            let resp_res = req.send().await;

            match resp_res {
                Ok(mut resp) => {
                    let status = resp.status();
                    if status.is_redirection() {
                        return Err(CoreError::SsrfBlocked(format!(
                            "HTTP redirect {status} blocked"
                        )));
                    }

                    if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                        && attempts <= MAX_RETRIES
                    {
                        if let Some(delay) = parse_retry_after(resp.headers()) {
                            tokio::time::sleep(delay).await;
                        } else {
                            sleep_backoff(attempts, self.base_backoff_ms).await;
                        }
                        continue;
                    }

                    if !status.is_success() {
                        return Err(CoreError::Llm(format!(
                            "LLM endpoint returned status {status}"
                        )));
                    }

                    let mut body = Vec::new();
                    while let Some(chunk) = resp.chunk().await.map_err(|e| {
                        CoreError::Llm(format!(
                            "stream read error: {}",
                            redact(&e.to_string()).text
                        ))
                    })? {
                        if body.len().saturating_add(chunk.len()) > self.max_response_bytes {
                            return Err(CoreError::Llm(format!(
                                "LLM response exceeded max_response_bytes ({})",
                                self.max_response_bytes
                            )));
                        }
                        body.extend_from_slice(&chunk);
                    }

                    let outer: ChatCompletionsResponse =
                        serde_json::from_slice(&body).map_err(|e| {
                            CoreError::Llm(format!("invalid chat completions envelope: {e}"))
                        })?;
                    let raw_content = outer
                        .choices
                        .first()
                        .map(|c| c.message.content.as_str())
                        .ok_or_else(|| CoreError::Llm("LLM returned zero choices".into()))?;
                    let content = strip_json_code_fence(raw_content);
                    let parsed: T = serde_json::from_str(content).map_err(|e| {
                        CoreError::Llm(format!("LLM output failed strict JSON schema: {e}"))
                    })?;
                    let est_tokens =
                        resolve_usage_tokens(outer.usage.as_ref(), prompt_bytes, body.len());

                    return Ok(LlmCompletion {
                        parsed,
                        redacted_count: total_redacted,
                        attempts,
                        est_tokens,
                    });
                }
                Err(err) => {
                    if let Some(reason) = extract_ssrf_error(&err) {
                        return Err(CoreError::SsrfBlocked(reason));
                    }
                    let retryable = err.is_timeout() || err.is_connect();
                    if retryable && attempts <= MAX_RETRIES {
                        sleep_backoff(attempts, self.base_backoff_ms).await;
                        continue;
                    }
                    return Err(CoreError::Llm(format!(
                        "LLM request failed: {}",
                        redact(&err.to_string()).text
                    )));
                }
            }
        }
    }
}

fn strip_json_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|idx| &rest[idx + 1..]).unwrap_or(rest);
        if let Some(body) = after_lang.trim_end().strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
}

async fn sleep_backoff(attempt: usize, base_backoff_ms: u64) {
    let shift = attempt.saturating_sub(1).min(5);
    let base_ms = base_backoff_ms.saturating_mul(1u64 << shift);
    let jitter_ms = if base_backoff_ms == 0 {
        0
    } else {
        let max_jitter = (base_backoff_ms / 4).clamp(1, 250);
        rand::thread_rng().gen_range(0..=max_jitter)
    };
    let delay = Duration::from_millis(base_ms.saturating_add(jitter_ms)).min(MAX_RETRY_AFTER);
    tokio::time::sleep(delay).await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    struct CountingSsrfResolver {
        calls: Arc<AtomicUsize>,
    }

    impl Resolve for CountingSsrfResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(Box::new(CoreError::SsrfBlocked(format!(
                    "resolved IP 169.254.169.254 for {} is blocked by SSRF policy",
                    name.as_str()
                )))
                    as Box<dyn std::error::Error + Send + Sync>)
            })
        }
    }

    #[tokio::test]
    async fn ssrf_resolver_error_fails_on_first_attempt_without_retry() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini",
                "daily_call_cap": 10,
                "monthly_call_cap": 100
            },
            "channels": {}
        }))
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = Arc::new(CountingSsrfResolver {
            calls: Arc::clone(&calls),
        });
        let client = LlmClient::new_with_resolver(
            &cfg,
            SecretString::new("demo-test-key-0001".into()),
            resolver,
        )
        .unwrap();

        let start = Instant::now();
        let err = client
            .chat_json::<serde_json::Value>((0, 0), None, &[ChatMessage::user_direct("ping")])
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::SsrfBlocked(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "SSRF error must fail immediately on attempt 1 without retrying"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn retry_after_parser_caps_at_ten_seconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(3)));

        headers.insert(RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(10)));

        headers.insert(RETRY_AFTER, "not-a-number".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[tokio::test]
    async fn probe_models_enforces_ssrf_and_blocks_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /v1/models "), "unexpected req: {req}");
                let resp = if idx == 0 {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}"
                } else {
                    "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": format!("http://127.0.0.1:{port}/v1/chat/completions"),
                "default_model": "gpt-4o-mini",
                "allow_insecure_local_test": true,
                "timeout_sec": 5
            },
            "channels": {}
        }))
        .unwrap();
        let client = LlmClient::new(&cfg, SecretString::new("demo-test-key".into())).unwrap();

        assert_eq!(client.probe_models().await.unwrap(), 200);
        let redir_err = client.probe_models().await.unwrap_err();
        assert!(matches!(redir_err, CoreError::SsrfBlocked(_)));
        srv.await.unwrap();

        // SSRF resolver error fails closed immediately.
        let ssrf_cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {}
        }))
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let ssrf_client = LlmClient::new_with_resolver(
            &ssrf_cfg,
            SecretString::new(String::new()),
            Arc::new(CountingSsrfResolver {
                calls: Arc::clone(&calls),
            }),
        )
        .unwrap();
        assert!(matches!(
            ssrf_client.probe_models().await,
            Err(CoreError::SsrfBlocked(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn from_optional_key_allows_keyless_loopback_only_and_omits_auth_header() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.starts_with("POST /v1/chat/completions "),
                "unexpected req: {req}"
            );
            assert!(
                !req.to_ascii_lowercase().contains("\r\nauthorization:"),
                "keyless loopback request must not send empty Authorization header: {req}"
            );
            let body = r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}],"usage":{"total_tokens":12}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let loopback_cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": format!("http://127.0.0.1:{port}/v1"),
                "default_model": "demo-local",
                "allow_insecure_local_test": true,
                "timeout_sec": 5
            },
            "channels": {}
        }))
        .unwrap();
        let client = LlmClient::from_optional_key(&loopback_cfg, None)
            .expect("keyless loopback with allow_insecure_local_test=true must construct");
        let res: LlmCompletion<serde_json::Value> = client
            .chat_json((0, 0), None, &[ChatMessage::user_untrusted("ping")])
            .await
            .unwrap();
        assert_eq!(res.parsed["ok"], true);
        srv.await.unwrap();

        // Fail closed when allow_insecure_local_test is false or host is remote.
        let mut blocked_local = loopback_cfg.clone();
        blocked_local.llm.allow_insecure_local_test = false;
        assert!(LlmClient::from_optional_key(&blocked_local, None).is_none());

        let remote_cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini",
                "allow_insecure_local_test": true
            },
            "channels": {}
        }))
        .unwrap();
        assert!(LlmClient::from_optional_key(&remote_cfg, None).is_none());
        assert!(
            LlmClient::from_optional_key(&remote_cfg, Some(SecretString::new("   ".into())))
                .is_none()
        );
    }

    #[test]
    fn resolve_usage_tokens_prefers_total_then_sum_then_char_estimate() {
        let with_total = ChatUsage {
            total_tokens: 1234,
            prompt_tokens: 1000,
            completion_tokens: 200,
        };
        assert_eq!(resolve_usage_tokens(Some(&with_total), 800, 400), 1234);

        let split_only = ChatUsage {
            total_tokens: 0,
            prompt_tokens: 900,
            completion_tokens: 150,
        };
        assert_eq!(resolve_usage_tokens(Some(&split_only), 800, 400), 1050);

        let empty_usage = ChatUsage {
            total_tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
        };
        assert_eq!(resolve_usage_tokens(Some(&empty_usage), 800, 400), 300);
        assert_eq!(resolve_usage_tokens(None, 800, 400), 300);
    }

    #[test]
    fn validate_endpoint_url_rejects_userinfo_query_and_fragment() {
        assert!(validate_endpoint_url("https://api.example.com/v1", false).is_ok());
        for bad in [
            "https://user:pass@api.example.com/v1",
            "https://api.example.com/v1?api_key=secret",
            "https://api.example.com/v1#frag",
        ] {
            assert!(
                validate_endpoint_url(bad, false).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }
}
