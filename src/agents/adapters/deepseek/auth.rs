use base64::prelude::*;
use hmac::{Hmac, KeyInit as _, Mac};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader};
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

/// Bucket `issuedAt` to 6-hour UTC windows with a 24-hour lifetime so repeated
/// Gateway health probes and RPC requests reuse the exact same deterministic
/// cookie fingerprint instead of appending a new 30-day device-binding record
/// into `$DSH_HOME/.credentials.yaml` on every request.
const DSH_COOKIE_BUCKET_MS: u64 = 6 * 3600 * 1000;
const DSH_COOKIE_LIFETIME_MS: u64 = 24 * 3600 * 1000;

/// Generate an authority-bound signed session cookie for DeepSeek Harness / dsh-client-connection.
///
/// Cookie name: `dsh-auth-` + base64url(sha256(authority))
/// Payload: `{ "version": 1, "authority": authority, "issuedAt": bucket, "expiresAt": bucket + 24h }`
/// Cookie value: `v1.` + base64url(payload) + `.` + base64url(hmac_sha256(secret_bytes, body))
pub fn generate_dsh_cookie(
    authority: &str,
    secret_b64url: &str,
) -> Result<(String, String), String> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;
    generate_dsh_cookie_at(authority, secret_b64url, now_ms)
}

pub fn generate_dsh_cookie_at(
    authority: &str,
    secret_b64url: &str,
    now_ms: u64,
) -> Result<(String, String), String> {
    let secret_bytes = BASE64_URL_SAFE_NO_PAD
        .decode(secret_b64url.trim())
        .map_err(|e| format!("Invalid base64url secret: {e}"))?;

    let mut hasher = Sha256::new();
    hasher.update(authority.as_bytes());
    let authority_hash = hasher.finalize();
    let cookie_name = format!("dsh-auth-{}", BASE64_URL_SAFE_NO_PAD.encode(authority_hash));

    let issued_ms = (now_ms / DSH_COOKIE_BUCKET_MS) * DSH_COOKIE_BUCKET_MS;
    let expires_ms = issued_ms + DSH_COOKIE_LIFETIME_MS;

    let payload = serde_json::json!({
        "version": 1,
        "authority": authority,
        "issuedAt": issued_ms,
        "expiresAt": expires_ms
    });

    let payload_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let body = BASE64_URL_SAFE_NO_PAD.encode(&payload_bytes);

    let mut mac = HmacSha256::new_from_slice(&secret_bytes)
        .map_err(|e| format!("HMAC key init failed: {e}"))?;
    mac.update(body.as_bytes());
    let sig = BASE64_URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());

    let cookie_value = format!("v1.{body}.{sig}");
    Ok((cookie_name, cookie_value))
}

/// Attempt to read the browser-session signing secret from `$DSH_HOME/.credentials.yaml`
/// or `$HOME/.dsh/.credentials.yaml`.
pub fn load_local_secret() -> Option<String> {
    let home = std::env::var("DSH_HOME")
        .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.dsh")))
        .ok()?;
    let path = std::path::Path::new(&home).join(".credentials.yaml");
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut in_browser_session = false;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.starts_with("client-connection/browser-session:") {
            in_browser_session = true;
            continue;
        }
        if in_browser_session {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
            if trimmed.starts_with("secret:") {
                let parts: Vec<&str> = trimmed.splitn(2, ':').collect();
                if parts.len() == 2 {
                    let secret = parts[1].trim();
                    if !secret.is_empty() {
                        return Some(secret.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Extract `DEEPSEEK_API_KEY` from a DeepSeek Harness `.credentials.yaml` file.
/// Supports both the v1 nested `refs:` layout and the pre-release flat layout.
pub fn parse_deepseek_api_key_from_yaml(content: &str) -> Option<String> {
    parse_deepseek_api_key_from_lines(content.lines().map(Ok::<_, std::io::Error>))
}

fn parse_deepseek_api_key_from_lines<I, S, E>(lines: I) -> Option<String>
where
    I: IntoIterator<Item = Result<S, E>>,
    S: AsRef<str>,
{
    let mut in_refs = false;
    let mut flat_hit: Option<String> = None;

    for line in lines {
        let Ok(line) = line else { break };
        let line = line.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            in_refs = trimmed == "refs:" || trimmed.starts_with("refs: ");
            if !in_refs {
                if let Some(val) = extract_yaml_kv(trimmed, "DEEPSEEK_API_KEY") {
                    flat_hit = Some(val);
                }
            }
            continue;
        }
        if in_refs {
            if let Some(val) = extract_yaml_kv(trimmed, "DEEPSEEK_API_KEY") {
                return Some(val);
            }
        }
    }

    flat_hit
}

fn extract_yaml_kv(trimmed_line: &str, key: &str) -> Option<String> {
    let rest = trimmed_line.strip_prefix(key)?.trim_start();
    let raw = rest.strip_prefix(':')?.trim();
    let val = if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw.split(" #").next().unwrap_or(raw).trim()
    };
    let val = val.trim();
    if val.is_empty() || val.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some(val.to_owned())
}

/// Resolve the DeepSeek API key using `@deepseek-ai/dsh-credentials-local` precedence:
/// `$DSH_HOME/.credentials.yaml` (else `$HOME/.dsh/.credentials.yaml`) > `DEEPSEEK_API_KEY` env var.
pub fn load_deepseek_api_key() -> Option<String> {
    if let Ok(home) =
        std::env::var("DSH_HOME").or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.dsh")))
    {
        let path = std::path::Path::new(&home).join(".credentials.yaml");
        if let Ok(file) = std::fs::File::open(path) {
            if let Some(key) = parse_deepseek_api_key_from_lines(BufReader::new(file).lines()) {
                return Some(key);
            }
        }
    }
    std::env::var("DEEPSEEK_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control()))
}

pub(crate) fn resolve_balance_url(base_url: Option<&str>) -> Option<String> {
    const OFFICIAL: &str = "https://api.deepseek.com/user/balance";
    let Some(raw) = base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(OFFICIAL.to_owned());
    };
    let parsed = reqwest::Url::parse(raw).ok()?;
    (parsed.scheme() == "https" && parsed.host_str() == Some("api.deepseek.com"))
        .then(|| OFFICIAL.to_owned())
}

/// Return the official DeepSeek public balance endpoint unless `DEEPSEEK_BASE_URL`
/// redirects traffic to a non-official host.
pub fn official_balance_url() -> Option<String> {
    let base = std::env::var("DEEPSEEK_BASE_URL").ok();
    resolve_balance_url(base.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v1_refs_and_flat_deepseek_api_key_with_quote_stripping() {
        let v1 = "version: 1\nrefs:\n  # comment\n  OTHER: 123\n  DEEPSEEK_API_KEY: \"sk-v1-secret\"\nrecords:\n  client-connection/browser-session:\n    secret: abc\n";
        assert_eq!(
            parse_deepseek_api_key_from_yaml(v1).as_deref(),
            Some("sk-v1-secret")
        );

        let flat = "DEEPSEEK_API_KEY: 'sk-flat-key'\n";
        assert_eq!(
            parse_deepseek_api_key_from_yaml(flat).as_deref(),
            Some("sk-flat-key")
        );

        let refs_wins = "DEEPSEEK_API_KEY: sk-flat\nrefs:\n  DEEPSEEK_API_KEY: sk-refs # inline\n";
        assert_eq!(
            parse_deepseek_api_key_from_yaml(refs_wins).as_deref(),
            Some("sk-refs")
        );

        let unrelated_section = "version: 1\nrecords:\n  DEEPSEEK_API_KEY: not-in-refs\n";
        assert_eq!(parse_deepseek_api_key_from_yaml(unrelated_section), None);
    }

    #[test]
    fn custom_base_url_blocks_sending_keys_to_official_endpoint() {
        assert_eq!(
            resolve_balance_url(None).as_deref(),
            Some("https://api.deepseek.com/user/balance")
        );
        assert_eq!(
            resolve_balance_url(Some("https://api.deepseek.com/anthropic")).as_deref(),
            Some("https://api.deepseek.com/user/balance")
        );
        assert_eq!(
            resolve_balance_url(Some("https://proxy.example.com/v1")),
            None
        );
        assert_eq!(
            resolve_balance_url(Some("http://api.deepseek.com/anthropic")),
            None
        );
    }

    #[test]
    fn generates_valid_cookie_structure() {
        let secret = "Qz1iQUfg3Hve5G6HgLLfie-xeSvi016I1X24SBL-WC8";
        let authority = "127.0.0.1:3080";
        let (name, value) = generate_dsh_cookie(authority, secret).unwrap();

        assert_eq!(name, "dsh-auth-VPhEEcLKeqRDBoBalzN2Nm7CnfxKhLE00pKIDWxt1sw");
        assert!(value.starts_with("v1."));

        let parts: Vec<&str> = value.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "v1");

        let payload_bytes = BASE64_URL_SAFE_NO_PAD.decode(parts[1]).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).unwrap();
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["authority"], "127.0.0.1:3080");
        let issued = payload["issuedAt"].as_u64().unwrap();
        let expires = payload["expiresAt"].as_u64().unwrap();
        assert!(issued > 0);
        assert_eq!(expires - issued, DSH_COOKIE_LIFETIME_MS);
    }

    #[test]
    fn reuses_cookie_within_bucket_and_rotates_across_buckets() {
        let secret = "Qz1iQUfg3Hve5G6HgLLfie-xeSvi016I1X24SBL-WC8";
        let authority = "127.0.0.1:3080";
        let base = DSH_COOKIE_BUCKET_MS * 100;
        let first = generate_dsh_cookie_at(authority, secret, base + 25_000).unwrap();
        let second =
            generate_dsh_cookie_at(authority, secret, base + DSH_COOKIE_BUCKET_MS - 1).unwrap();
        let next_bucket =
            generate_dsh_cookie_at(authority, secret, base + DSH_COOKIE_BUCKET_MS).unwrap();
        assert_eq!(first, second);
        assert_ne!(first.1, next_bucket.1);
    }
}
