//! Local Sign in with ChatGPT. Flow/parameter handling informed by Magpie's
//! Codex provider (MIT, copyright 2026 yetone); see THIRD_PARTY_NOTICES.
//! Credentials never enter frontend profiles or job artifacts.
use crate::{util::validate_path_segment, CommandResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const ISSUER: &str = "https://auth.openai.com";
pub(crate) const API: &str = "https://chatgpt.com/backend-api/codex";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const VERSION: &str = "0.169.1";
const REDIRECT: &str = "http://localhost:1455/auth/callback";
const SCOPE: &str = "openid profile email offline_access api.connectors.read api.connectors.invoke";
const SERVICE: &str = "com.ielts.author.studio.chatgpt";

#[derive(Serialize, Deserialize, Clone)]
struct Credentials {
    client_id: String,
    subject: String,
    email: String,
    access_token: String,
    refresh_token: String,
    id_token: String,
    account_id: String,
    expires_at: i64,
}

#[derive(Clone, Deserialize)]
struct Identity {
    sub: String,
    #[serde(default)]
    email: String,
    nonce: String,
    #[serde(rename = "https://api.openai.com/auth")]
    auth: Account,
}
#[derive(Clone, Deserialize)]
struct Account {
    chatgpt_account_id: String,
}

struct Attempt {
    state: Mutex<Value>,
    cancelled: AtomicBool,
    profile_id: String,
    root: PathBuf,
}
static ATTEMPTS: OnceLock<Mutex<HashMap<String, Arc<Attempt>>>> = OnceLock::new();
static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static PAUSED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
pub(crate) fn pause(id: &str) {
    if let Ok(mut set) = PAUSED.get_or_init(Default::default).lock() {
        set.insert(id.into());
    }
}
pub(crate) fn clear_pause(id: &str) {
    if let Ok(mut set) = PAUSED.get_or_init(Default::default).lock() {
        set.remove(id);
    }
}

fn attempts() -> &'static Mutex<HashMap<String, Arc<Attempt>>> {
    ATTEMPTS.get_or_init(Default::default)
}
fn account_lock(id: &str) -> CommandResult<Arc<Mutex<()>>> {
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "chatgpt_lock_failed")?;
    Ok(locks.entry(id.to_string()).or_default().clone())
}
fn process_lock(id: &str) -> CommandResult<std::fs::File> {
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(std::env::temp_dir().join(format!("pdf2test-oauth-{digest}.lock")))
        .map_err(|_| "chatgpt_lock_failed")?;
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            Err(_) => return Err("chatgpt_lock_timeout".into()),
        }
    }
}
fn client() -> CommandResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "chatgpt_http_client_failed".into())
}
fn entry(id: &str) -> CommandResult<keyring::Entry> {
    validate_path_segment("profile_id", id)?;
    keyring::Entry::new(SERVICE, id).map_err(|_| "chatgpt_secure_storage_unavailable".into())
}
/// Readers that do not hold the account lock can race `save`, which deletes the
/// old chunks right after switching the manifest. Retry once when the manifest
/// changed underneath us (no lock: callers may already hold it).
fn retry_on_generation_change<T>(
    generation: impl Fn() -> Option<String>,
    load: impl Fn() -> CommandResult<T>,
) -> CommandResult<T> {
    let before = generation();
    load().or_else(|error| {
        if generation() != before {
            load()
        } else {
            Err(error)
        }
    })
}
fn load(id: &str) -> CommandResult<Credentials> {
    retry_on_generation_change(|| entry(id).ok()?.get_password().ok(), || load_once(id))
}
/// Signed-in account id, used only as input to an opaque session-key digest.
pub(crate) fn account_identity(id: &str) -> Option<String> {
    load(id).ok().map(|c| c.account_id)
}
fn load_once(id: &str) -> CommandResult<Credentials> {
    let manifest: SecretManifest = serde_json::from_str(
        &entry(id)?
            .get_password()
            .map_err(|_| "chatgpt_sign_in_required")?,
    )
    .map_err(|_| "chatgpt_credentials_invalid")?;
    if manifest.parts == 0 || manifest.parts > 128 {
        return Err("chatgpt_credentials_invalid".into());
    }
    validate_path_segment("secret_generation", &manifest.generation)?;
    let mut encoded = String::new();
    for i in 0..manifest.parts {
        encoded.push_str(
            &entry(&part_id(id, &manifest.generation, i))?
                .get_password()
                .map_err(|_| "chatgpt_credentials_incomplete")?,
        );
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "chatgpt_credentials_invalid")?;
    let c: Credentials = serde_json::from_slice(&raw).map_err(|_| "chatgpt_sign_in_required")?;
    if c.client_id != CLIENT_ID || c.account_id.trim().is_empty() {
        return Err("chatgpt_sign_in_required".into());
    }
    Ok(c)
}
#[derive(Serialize, Deserialize)]
struct SecretManifest {
    generation: String,
    parts: usize,
}
fn part_id(id: &str, generation: &str, part: usize) -> String {
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()));
    format!("oauth-{digest}-{generation}-{part}")
}
fn remove_parts(id: &str, m: &SecretManifest) -> CommandResult<()> {
    if m.parts > 128 {
        return Err("chatgpt_credentials_invalid".into());
    }
    for i in 0..m.parts {
        match entry(&part_id(id, &m.generation, i))?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err("chatgpt_secure_storage_delete_failed".into()),
        }
    }
    Ok(())
}
fn delete_secret(id: &str) -> CommandResult<()> {
    if let Ok(raw) = entry(id)?.get_password() {
        if let Ok(m) = serde_json::from_str::<SecretManifest>(&raw) {
            remove_parts(id, &m)?;
        }
    }
    match entry(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("chatgpt_secure_storage_delete_failed".into()),
    }
}
fn save(id: &str, c: &Credentials) -> CommandResult<()> {
    // Windows Credential Manager has a 2560-byte UTF-16 blob limit. Base64
    // chunks stay below it on every OS. Commit a small manifest only after all
    // chunks exist, so refresh never exposes a half-updated token generation.
    let encoded = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(c).map_err(|_| "chatgpt_credentials_encode_failed")?);
    let manifest = SecretManifest {
        generation: uuid::Uuid::new_v4().simple().to_string(),
        parts: encoded.len().div_ceil(1000),
    };
    if manifest.parts > 128 {
        return Err("chatgpt_credentials_too_large".into());
    }
    let old = entry(id)?
        .get_password()
        .ok()
        .and_then(|raw| serde_json::from_str::<SecretManifest>(&raw).ok());
    let result = (|| {
        for (i, chunk) in encoded.as_bytes().chunks(1000).enumerate() {
            entry(&part_id(id, &manifest.generation, i))?
                .set_password(
                    std::str::from_utf8(chunk).map_err(|_| "chatgpt_credentials_encode_failed")?,
                )
                .map_err(|_| "chatgpt_secure_storage_unavailable")?;
        }
        entry(id)?
            .set_password(
                &serde_json::to_string(&manifest)
                    .map_err(|_| "chatgpt_credentials_encode_failed")?,
            )
            .map_err(|_| "chatgpt_secure_storage_unavailable")?;
        Ok::<(), String>(())
    })();
    if result.is_err() {
        let _ = remove_parts(id, &manifest);
    } else if let Some(old) = old {
        let _ = remove_parts(id, &old);
    }
    result
}
fn random() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}
fn json_response(response: reqwest::blocking::Response) -> CommandResult<Value> {
    let status = response.status();
    let mut bytes = Vec::new();
    response
        .take(1_048_577)
        .read_to_end(&mut bytes)
        .map_err(|_| "chatgpt_http_body_failed")?;
    if bytes.len() > 1_048_576 {
        return Err("chatgpt_http_body_too_large".into());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "chatgpt_http_invalid_json")?;
    if !status.is_success() {
        // Only emit machine codes, never raw token endpoint responses.
        let code = value["error"]
            .as_str()
            .or_else(|| value["error"]["code"].as_str())
            .unwrap_or("request_failed");
        let code: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(100)
            .collect();
        return Err(format!("chatgpt_http_{}:{code}", status.as_u16()));
    }
    Ok(value)
}
fn post_token(form: &[(&str, &str)]) -> CommandResult<Value> {
    json_response(
        client()?
            .post(format!("{ISSUER}/oauth/token"))
            .form(form)
            .send()
            .map_err(|_| "chatgpt_token_network_failed")?,
    )
}

fn discovery() -> CommandResult<Value> {
    json_response(
        client()?
            .get(format!("{ISSUER}/.well-known/openid-configuration"))
            .send()
            .map_err(|_| "chatgpt_discovery_failed")?,
    )
}
fn trusted_url(url: &str) -> CommandResult<reqwest::Url> {
    let url = reqwest::Url::parse(url).map_err(|_| "chatgpt_discovery_url_invalid")?;
    if url.scheme() != "https"
        || url.host_str() != Some("auth.openai.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
    {
        return Err("chatgpt_discovery_url_invalid".into());
    }
    Ok(url)
}
fn verify_identity(token: &str, client_id: &str, nonce: &str) -> CommandResult<Identity> {
    let config = discovery()?;
    let jwks_url = trusted_url(config["jwks_uri"].as_str().ok_or("chatgpt_jwks_missing")?)?;
    let set: JwkSet = serde_json::from_value(json_response(
        client()?
            .get(jwks_url)
            .send()
            .map_err(|_| "chatgpt_jwks_failed")?,
    )?)
    .map_err(|_| "chatgpt_jwks_invalid")?;
    verify_with_keys(token, client_id, nonce, &set)
}
fn verify_with_keys(
    token: &str,
    client_id: &str,
    nonce: &str,
    set: &JwkSet,
) -> CommandResult<Identity> {
    let header = decode_header(token).map_err(|_| "chatgpt_id_token_invalid")?;
    if header.alg != Algorithm::RS256 {
        return Err("chatgpt_id_token_algorithm_invalid".into());
    }
    let jwk = set
        .find(
            header
                .kid
                .as_deref()
                .ok_or("chatgpt_id_token_kid_missing")?,
        )
        .ok_or("chatgpt_id_token_key_missing")?;
    let key = DecodingKey::from_jwk(jwk).map_err(|_| "chatgpt_id_token_key_invalid")?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[client_id]);
    validation.set_issuer(&[ISSUER]);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    let identity = decode::<Identity>(token, &key, &validation)
        .map_err(|_| "chatgpt_id_token_verification_failed")?
        .claims;
    if identity.nonce != nonce || identity.sub.is_empty() {
        return Err("chatgpt_identity_mismatch".into());
    }
    Ok(identity)
}

// Unverified claims can only shorten a session or reject a mismatch.
// Account selection always comes from the verified login identity.
fn token_hints(token: &str) -> Option<Value> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice(&payload).ok()
}

fn credentials(
    reply: &Value,
    old: Option<&Credentials>,
    client_id: &str,
    identity: Option<Identity>,
) -> CommandResult<Credentials> {
    let access = reply["access_token"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("chatgpt_access_token_missing")?;
    let refresh = reply["refresh_token"]
        .as_str()
        .filter(|v| !v.is_empty())
        .or_else(|| old.map(|c| c.refresh_token.as_str()))
        .ok_or("chatgpt_refresh_token_missing")?;
    let now = chrono::Utc::now().timestamp();
    // The token endpoint may omit expires_in. Use exp only as a refresh timer.
    let expires_at = reply["expires_in"]
        .as_i64()
        .map(|n| now.saturating_add(n))
        .or_else(|| token_hints(access)?["exp"].as_i64())
        .filter(|exp| *exp > now && *exp < now + 31_536_000)
        .ok_or("chatgpt_token_lifetime_invalid")?;
    let (subject, email, account_id) = if let Some(i) = identity {
        (i.sub, i.email, i.auth.chatgpt_account_id)
    } else {
        let c = old.ok_or("chatgpt_identity_missing")?;
        (c.subject.clone(), c.email.clone(), c.account_id.clone())
    };
    if account_id.trim().is_empty() {
        return Err("chatgpt_account_missing".into());
    }
    for token in [Some(access), reply["id_token"].as_str()]
        .into_iter()
        .flatten()
    {
        if let Some(hints) = token_hints(token) {
            if hints["https://api.openai.com/auth"]["chatgpt_account_id"]
                .as_str()
                .is_some_and(|v| v != account_id)
            {
                return Err("chatgpt_identity_mismatch".into());
            }
        }
    }
    Ok(Credentials {
        client_id: client_id.into(),
        subject,
        email,
        access_token: access.into(),
        refresh_token: refresh.into(),
        id_token: reply["id_token"]
            .as_str()
            .map(str::to_string)
            .or_else(|| old.map(|c| c.id_token.clone()))
            .unwrap_or_default(),
        account_id,
        expires_at,
    })
}

pub(crate) fn public_status(id: &str) -> Value {
    match load(id) {
        Ok(c) => {
            json!({"connected":true,"email":c.email,"expiresAt":c.expires_at})
        }
        Err(_) => json!({"connected":false}),
    }
}

/// A single account lock serializes refresh and logout. Recheck the token after
/// acquiring it so a concurrent 401 cannot rotate the replacement twice.
fn access_token(id: &str, rejected: Option<&str>) -> CommandResult<Credentials> {
    let lock = account_lock(id)?;
    let _guard = lock.lock().map_err(|_| "chatgpt_lock_failed")?;
    let _process_guard = process_lock(id)?;
    let old = load(id)?;
    if old.expires_at > chrono::Utc::now().timestamp() + 180
        && rejected != Some(old.access_token.as_str())
    {
        return Ok(old);
    }
    let reason = if rejected == Some(old.access_token.as_str()) {
        "unauthorized_recovery"
    } else {
        "proactive_expiry"
    };
    let request = client()?.post(format!("{ISSUER}/oauth/token")).json(&json!({
        "grant_type":"refresh_token","client_id":CLIENT_ID,"refresh_token":old.refresh_token,"refresh_reason":reason
    }));
    let reply = match json_response(request.send().map_err(|_| "chatgpt_token_network_failed")?) {
        Ok(value) => value,
        Err(error) => {
            if [
                "invalid_grant",
                "invalid_refresh_token",
                "token_expired",
                "refresh_token_expired",
                "refresh_token_invalidated",
                "refresh_token_reused",
            ]
            .iter()
            .any(|code| error.ends_with(&format!(":{code}")))
            {
                delete_secret(id)?;
                return Err("chatgpt_sign_in_required".into());
            }
            return Err(error);
        }
    };
    let renewed = credentials(&reply, Some(&old), &old.client_id, None)?;
    save(id, &renewed)?;
    Ok(renewed)
}

fn signed(
    request: reqwest::blocking::RequestBuilder,
    c: &Credentials,
) -> reqwest::blocking::RequestBuilder {
    request
        .bearer_auth(&c.access_token)
        .header("chatgpt-account-id", &c.account_id)
        .header("OpenAI-Beta", "responses=experimental")
        .header("version", VERSION)
        .header("originator", "codex_cli_rs")
        .header(
            "User-Agent",
            format!(
                "codex_cli_rs/{VERSION} ({}; {}) PDF2Test/{}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                env!("CARGO_PKG_VERSION")
            ),
        )
}

pub(crate) fn inference_request(
    request: reqwest::blocking::RequestBuilder,
    profile: &Value,
    rejected: Option<&str>,
) -> CommandResult<(reqwest::blocking::RequestBuilder, String)> {
    let id = profile["profileId"]
        .as_str()
        .ok_or("chatgpt_profile_missing")?;
    if PAUSED
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "chatgpt_lock_failed")?
        .contains(id)
    {
        return Err("usage_limit_reached".into());
    }
    let c = access_token(id, rejected)?;
    let model = profile["model"].as_str().ok_or("llm_model_missing")?;
    let request = signed(request, &c)
        .header("Accept", "text/event-stream")
        .header("X-Codex-Routing-Hint", format!("model={model}"));
    Ok((request, c.access_token))
}

fn catalog(result: &Value) -> CommandResult<Value> {
    let mut models = result["models"]
        .as_array()
        .ok_or("chatgpt_models_invalid")?
        .iter()
        .filter(|m| m["visibility"] != "hide")
        .collect::<Vec<_>>();
    models.sort_by_key(|m| m["priority"].as_i64().unwrap_or(i64::MAX));
    let list = models
        .into_iter()
        .filter_map(|m| {
            let slug = m["slug"].as_str()?.trim();
            if slug.is_empty() {
                return None;
            }
            Some(json!({"slug":slug,"displayName":m["display_name"].as_str().unwrap_or(slug)}))
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return Err("chatgpt_models_empty".into());
    }
    Ok(json!(list))
}

pub(crate) fn models(id: &str) -> CommandResult<Value> {
    let client = client()?;
    let send = |c: &Credentials| {
        signed(
            client.get(format!("{API}/models?client_version={VERSION}")),
            c,
        )
        .send()
        .map_err(|_| "chatgpt_models_network_failed")
    };
    let c = access_token(id, None)?;
    let mut response = send(&c)?;
    if response.status().as_u16() == 401 {
        response = send(&access_token(id, Some(&c.access_token))?)?;
    }
    catalog(&json_response(response)?)
}

pub(crate) fn start(root: &Path, profile_id: Option<String>) -> CommandResult<Value> {
    let id =
        profile_id.unwrap_or_else(|| format!("profile-chatgpt-{}", uuid::Uuid::new_v4().simple()));
    validate_path_segment("profile_id", &id)?;
    if let Ok(profile) = crate::llm_profiles::find_profile(root, &id) {
        if profile["authMode"] != "chatgpt_oauth" {
            return Err("chatgpt_profile_auth_mode_mismatch".into());
        }
    }
    let mut map = attempts().lock().map_err(|_| "chatgpt_lock_failed")?;
    map.retain(|_, a| {
        a.state
            .lock()
            .map(|s| s["state"] == "pending")
            .unwrap_or(false)
    });
    if map
        .values()
        .any(|a| a.root == root && !a.cancelled.load(Ordering::SeqCst))
    {
        return Err("chatgpt_login_in_progress".into());
    }
    let listener =
        TcpListener::bind("127.0.0.1:1455").map_err(|_| "chatgpt_callback_bind_failed")?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "chatgpt_callback_bind_failed")?;
    let state = random();
    let nonce = random();
    let verifier = random();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = reqwest::Url::parse(&format!("{ISSUER}/oauth/authorize"))
        .map_err(|_| "chatgpt_authorize_url_invalid")?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT),
        ("scope", SCOPE),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "codex_cli_rs"),
    ]);
    let attempt_id = uuid::Uuid::new_v4().to_string();
    let attempt = Arc::new(Attempt {
        state: Mutex::new(json!({"state":"pending","profileId":id})),
        cancelled: AtomicBool::new(false),
        profile_id: id,
        root: root.to_path_buf(),
    });
    map.insert(attempt_id.clone(), attempt.clone());
    drop(map);
    let response = json!({"attemptId":attempt_id,"profileId":attempt.profile_id,"authorizationUrl":url.as_str()});
    thread::spawn(move || {
        let outcome = listen(&attempt, listener, &state, &nonce, &verifier);
        if let Ok(mut status) = attempt.state.lock() {
            *status = match outcome {
                Ok(()) => json!({"state":"done","profileId":attempt.profile_id}),
                Err(error) => {
                    json!({"state":if attempt.cancelled.load(Ordering::SeqCst){"cancelled"}else{"failed"},"error":error,"profileId":attempt.profile_id})
                }
            };
        }
    });
    Ok(response)
}

fn listen(
    a: &Attempt,
    listener: TcpListener,
    state: &str,
    nonce: &str,
    verifier: &str,
) -> CommandResult<()> {
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        if a.cancelled.load(Ordering::SeqCst) {
            return Err("chatgpt_login_cancelled".into());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(_) => return Err("chatgpt_callback_failed".into()),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 1024];
        while bytes.len() < 16_384 && !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            }
        }
        let raw = String::from_utf8_lossy(&bytes);
        let first = raw.lines().next().unwrap_or("");
        let mut words = first.split_whitespace();
        let method = words.next();
        let target = words.next().unwrap_or("");
        let url = reqwest::Url::parse(&format!("http://127.0.0.1{target}"));
        let valid = url
            .as_ref()
            .ok()
            .filter(|u| u.path() == "/auth/callback")
            .map(|u| u.query_pairs().collect::<HashMap<_, _>>());
        let valid = valid
            .as_ref()
            .filter(|q| method == Some("GET") && q.get("state").map(|v| v.as_ref()) == Some(state));
        if valid.is_none() {
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            continue;
        }
        let q = valid.unwrap();
        let result = (|| {
            if q.contains_key("error") {
                return Err("chatgpt_authorization_declined".into());
            }
            if q.get("client_id").is_some_and(|v| v != CLIENT_ID) {
                return Err("chatgpt_client_id_mismatch".into());
            }
            let reply = post_token(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                (
                    "code",
                    q.get("code")
                        .map(|v| v.as_ref())
                        .ok_or("chatgpt_code_missing")?,
                ),
                ("code_verifier", verifier),
                ("redirect_uri", REDIRECT),
            ])?;
            let identity = verify_identity(
                reply["id_token"]
                    .as_str()
                    .ok_or("chatgpt_id_token_missing")?,
                CLIENT_ID,
                nonce,
            )?;
            let c = credentials(&reply, None, CLIENT_ID, Some(identity))?;
            let lock = account_lock(&a.profile_id)?;
            let _guard = lock.lock().map_err(|_| "chatgpt_lock_failed")?;
            let _process_guard = process_lock(&a.profile_id)?;
            if a.cancelled.load(Ordering::SeqCst) {
                return Err("chatgpt_login_cancelled".into());
            }
            if load(&a.profile_id)
                .is_ok_and(|old| old.subject != c.subject || old.account_id != c.account_id)
            {
                return Err("chatgpt_identity_mismatch".into());
            }
            let mut profiles = crate::llm_profiles::load_profiles(&a.root)?;
            let existing = profiles
                .iter()
                .find(|p| p["profileId"] == a.profile_id)
                .cloned();
            profiles.retain(|p| p["profileId"] != a.profile_id);
            let mut profile=existing.unwrap_or_else(||json!({"profileId":a.profile_id,"name":"ChatGPT (Codex)","provider":"OpenAiCompatible","baseUrl":API,"model":"","protocol":"responses","authMode":"chatgpt_oauth","temperature":0,"timeoutMs":240000,"forceJson":true}));
            if !crate::llm_responses::is_oauth(&profile) {
                return Err("chatgpt_profile_auth_mode_mismatch".into());
            }
            profile["baseUrl"] = json!(API);
            profile["protocol"] = json!("responses");
            save(&a.profile_id, &c)?;
            clear_pause(&a.profile_id);
            profile["enabled"] = json!(false); // Enable only after completed inference.
            profiles.insert(0, profile);
            crate::llm_profiles::save_profiles(&a.root, &profiles)
        })();
        let page = if result.is_ok() {
            "ChatGPT connected. Return to PDF2Test to select a model and test the connection."
        } else {
            "ChatGPT sign-in did not finish. Return to PDF2Test for details."
        };
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",page.len());
        let _ = stream.write_all(response.as_bytes());
        return result;
    }
    Err("chatgpt_login_timeout".into())
}

pub(crate) fn login_state(root: &Path, id: &str, cancel: bool) -> CommandResult<Value> {
    let map = attempts().lock().map_err(|_| "chatgpt_lock_failed")?;
    let attempt = map
        .get(id)
        .filter(|a| a.root == root)
        .ok_or("chatgpt_attempt_not_found")?;
    if cancel {
        attempt.cancelled.store(true, Ordering::SeqCst);
    }
    let status = attempt
        .state
        .lock()
        .map_err(|_| "chatgpt_lock_failed")?
        .clone();
    Ok(status)
}

pub(crate) fn disconnect(root: &Path, id: &str) -> CommandResult<Value> {
    validate_path_segment("profile_id", id)?;
    {
        let map = attempts().lock().map_err(|_| "chatgpt_lock_failed")?;
        for a in map
            .values()
            .filter(|a| a.root == root && a.profile_id == id)
        {
            a.cancelled.store(true, Ordering::SeqCst);
        }
    }
    let lock = account_lock(id)?;
    let _guard = lock.lock().map_err(|_| "chatgpt_lock_failed")?;
    let _process_guard = process_lock(id)?;
    let c = load(id).ok();
    delete_secret(id)?;
    let mut profiles = crate::llm_profiles::load_profiles(root)?;
    if let Some(p) = profiles.iter_mut().find(|p| p["profileId"] == id) {
        p["enabled"] = json!(false);
    }
    crate::llm_profiles::save_profiles(root, &profiles)?;
    let mut revoked = true;
    if let Some(c) = c {
        let result = (|| {
            let config = discovery()?;
            let url = trusted_url(
                config["revocation_endpoint"]
                    .as_str()
                    .ok_or("chatgpt_revocation_missing")?,
            )?;
            let response = client()?
                .post(url)
                .form(&[
                    ("client_id", c.client_id.as_str()),
                    ("token", c.refresh_token.as_str()),
                    ("token_type_hint", "refresh_token"),
                ])
                .send()
                .map_err(|_| "chatgpt_revocation_failed")?;
            if !response.status().is_success() {
                return Err("chatgpt_revocation_failed".into());
            }
            Ok::<(), String>(())
        })();
        revoked = result.is_ok();
    }
    Ok(json!({"connected":false,"revoked":revoked}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callback_state_and_cancel_are_local_and_isolated() {
        let root = std::env::temp_dir().join(format!("oauth-callback-{}", uuid::Uuid::new_v4()));
        let first = start(&root, None).unwrap();
        let url = reqwest::Url::parse(first["authorizationUrl"].as_str().unwrap()).unwrap();
        let q = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(url.path(), "/oauth/authorize");
        assert_eq!(q["client_id"], CLIENT_ID);
        assert_eq!(q["codex_cli_simplified_flow"], "true");
        assert_eq!(q["redirect_uri"], REDIRECT);
        assert!(!q.contains_key("resource"));
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["scope"], SCOPE);
        let callback = q["redirect_uri"].as_ref();
        assert_eq!(
            client()
                .unwrap()
                .get(format!("{callback}?state=wrong&error=access_denied"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        let attempt = first["attemptId"].as_str().unwrap();
        let profile = first["profileId"].as_str().unwrap();
        assert_eq!(
            login_state(&root, attempt, false).unwrap()["state"],
            "pending"
        );
        assert!(login_state(&root.join("other"), attempt, false).is_err());
        let mut returned = reqwest::Url::parse(callback).unwrap();
        returned
            .query_pairs_mut()
            .extend_pairs([("state", q["state"].as_ref()), ("client_id", CLIENT_ID)]);
        assert!(client()
            .unwrap()
            .get(returned)
            .send()
            .unwrap()
            .status()
            .is_success());
        let deadline = Instant::now() + Duration::from_secs(5);
        while login_state(&root, attempt, false).unwrap()["state"] == "pending"
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            login_state(&root, attempt, false).unwrap()["error"],
            "chatgpt_code_missing"
        );
        let second = start(&root, Some(profile.into())).unwrap();
        let second_id = second["attemptId"].as_str().unwrap();
        login_state(&root, second_id, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while login_state(&root, second_id, false).unwrap()["state"] == "pending"
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            login_state(&root, second_id, false).unwrap()["state"],
            "cancelled"
        );
        assert!(!root.exists());
    }
    #[test]
    fn load_retries_once_when_a_concurrent_save_switches_generation() {
        let manifest = std::cell::Cell::new(1);
        let calls = std::cell::Cell::new(0);
        let generation = || Some(manifest.get().to_string());
        let value = retry_on_generation_change(generation, || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                manifest.set(2);
                return Err("chatgpt_credentials_incomplete".into());
            }
            Ok(7)
        });
        assert_eq!((value.unwrap(), calls.get()), (7, 2));
        calls.set(0);
        let unchanged: CommandResult<i32> = retry_on_generation_change(generation, || {
            calls.set(calls.get() + 1);
            Err("chatgpt_sign_in_required".into())
        });
        assert!(unchanged.is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn verifies_signature_issuer_audience_expiry_and_nonce() {
        use rsa::{pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts};
        let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let set:JwkSet=serde_json::from_value(json!({"keys":[{"kid":"synthetic-test-key","kty":"RSA","alg":"RS256","n":URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()),"e":URL_SAFE_NO_PAD.encode(private.e().to_bytes_be())}]})).unwrap();
        let key =
            jsonwebtoken::EncodingKey::from_rsa_der(private.to_pkcs1_der().unwrap().as_bytes());
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("synthetic-test-key".into());
        let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"acct"},"sub":"user","email":"test@example.com","nonce":"nonce","aud":"client","iss":ISSUER,"exp":chrono::Utc::now().timestamp()+3600});
        let sign = |c: &Value| jsonwebtoken::encode(&header, c, &key).unwrap();
        let token = sign(&claims);
        assert!(verify_with_keys(&token, "client", "nonce", &set).is_ok());
        assert!(verify_with_keys(&token, "wrong-client", "nonce", &set).is_err());
        assert!(verify_with_keys(&token, "client", "wrong-nonce", &set).is_err());
        let mut expired = claims.clone();
        expired["exp"] = json!(1);
        assert!(verify_with_keys(&sign(&expired), "client", "nonce", &set).is_err());
        let mut issuer = claims.clone();
        issuer["iss"] = json!("https://example.com");
        assert!(verify_with_keys(&sign(&issuer), "client", "nonce", &set).is_err());
        let mut tampered = token.into_bytes();
        let len = tampered.len();
        tampered[len - 8] = if tampered[len - 8] == b'A' {
            b'B'
        } else {
            b'A'
        };
        assert!(verify_with_keys(
            std::str::from_utf8(&tampered).unwrap(),
            "client",
            "nonce",
            &set
        )
        .is_err());
    }
    #[test]
    fn token_permission_and_refresh_rotation() {
        let identity = Identity {
            sub: "sub".into(),
            email: "test@example.com".into(),
            nonce: "n".into(),
            auth: Account {
                chatgpt_account_id: "acct".into(),
            },
        };
        let old=credentials(&json!({"access_token":"a","refresh_token":"r1","expires_in":3600,"scope":SCOPE,"id_token":"id"}),None,"client",Some(identity)).unwrap();
        let new = credentials(
            &json!({"access_token":"b","refresh_token":"r2","expires_in":3600}),
            Some(&old),
            "client",
            None,
        )
        .unwrap();
        assert_eq!(new.refresh_token, "r2");
        assert_eq!(new.account_id, "acct");
        let other=URL_SAFE_NO_PAD.encode(json!({"exp":chrono::Utc::now().timestamp()+3600,"https://api.openai.com/auth":{"chatgpt_account_id":"other"}}).to_string());
        assert!(
            matches!(credentials(&json!({"access_token":format!("header.{other}.signature")}),Some(&old),CLIENT_ID,None),Err(e) if e=="chatgpt_identity_mismatch")
        );
        let request = signed(client().unwrap().get(API), &new).build().unwrap();
        assert_eq!(request.headers()["authorization"], "Bearer b");
        assert_eq!(request.headers()["chatgpt-account-id"], "acct");
        assert_eq!(catalog(&json!({"models":[{"slug":"hidden","visibility":"hide"},{"slug":"b","priority":2},{"slug":"a","priority":1}]})).unwrap(),json!([{"slug":"a","displayName":"a"},{"slug":"b","displayName":"b"}]));
        assert!(credentials(
            &json!({"access_token":"a","expires_in":0}),
            None,
            "client",
            None
        )
        .is_err());
        assert!(trusted_url("https://auth.openai.com.evil.test/jwks").is_err());
    }
    #[test]
    #[ignore = "uses OS credential storage with synthetic tokens only"]
    fn secure_storage_large_rotating_credentials_roundtrip() {
        let id = format!("test-oauth-{}", uuid::Uuid::new_v4().simple());
        let mut c = Credentials {
            client_id: CLIENT_ID.into(),
            subject: "subject".into(),
            email: "测试@example.com".into(),
            access_token: "A".repeat(8000),
            refresh_token: "R".repeat(4000),
            id_token: "I".repeat(8000),
            account_id: "acct".into(),
            expires_at: chrono::Utc::now().timestamp() + 3600,
        };
        let result = (|| {
            save(&id, &c)?;
            assert_eq!(load(&id)?.access_token, c.access_token);
            let profile = json!({"profileId":id,"model":"test-model"});
            let unsigned = client()?.post(format!("{API}/responses"));
            let (signed, _) = inference_request(unsigned, &profile, None)?;
            let request = signed.build().unwrap();
            assert_eq!(request.headers()["accept"], "text/event-stream");
            assert_eq!(request.headers()["chatgpt-account-id"], "acct");
            assert_eq!(
                request.headers()["x-codex-routing-hint"],
                "model=test-model"
            );
            assert_eq!(request.headers().get_all("authorization").iter().count(), 1);
            c.refresh_token = "N".repeat(6000);
            save(&id, &c)?;
            assert_eq!(load(&id)?.refresh_token, c.refresh_token);
            Ok::<(), String>(())
        })();
        let cleanup = delete_secret(&id);
        result.unwrap();
        cleanup.unwrap();
        assert!(load(&id).is_err());
    }
}
