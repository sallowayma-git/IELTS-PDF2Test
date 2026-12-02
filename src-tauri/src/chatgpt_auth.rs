//! Local Sign in with ChatGPT. Flow/parameter handling informed by Magpie's
//! chatgpt-api provider (MIT, copyright 2026 yetone); see THIRD_PARTY_NOTICES.
//! Credentials never enter frontend profiles or job artifacts.
use crate::{
    util::{read_json, validate_path_segment, write_json},
    CommandResult,
};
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
pub(crate) const API: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DIRECT: &str = "chatgpt.tokens.use.direct";
const SERVICE: &str = "com.ielts.author.studio.chatgpt";

#[derive(Serialize, Deserialize, Clone)]
struct Credentials {
    client_id: String,
    subject: String,
    email: String,
    access_token: String,
    refresh_token: String,
    id_token: String,
    scopes: Vec<String>,
    expires_at: i64,
}

#[derive(Clone, Deserialize)]
struct Identity {
    sub: String,
    #[serde(default)]
    email: String,
    nonce: String,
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
fn load(id: &str) -> CommandResult<Credentials> {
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
    serde_json::from_slice(&raw).map_err(|_| "chatgpt_credentials_invalid".into())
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
fn registration(root: &Path, id: &str) -> PathBuf {
    root.join("config")
        .join("chatgpt")
        .join(format!("{id}.json"))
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
            .post(format!("{ISSUER}/api/accounts/oauth/token"))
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
    let lifetime = reply["expires_in"]
        .as_i64()
        .filter(|n| *n > 0 && *n < 31_536_000)
        .ok_or("chatgpt_token_lifetime_invalid")?;
    let scopes = reply["scope"]
        .as_str()
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .or_else(|| old.map(|c| c.scopes.clone()))
        .unwrap_or_default();
    let (subject, email) = if let Some(i) = identity {
        (i.sub, i.email)
    } else {
        let c = old.ok_or("chatgpt_identity_missing")?;
        (c.subject.clone(), c.email.clone())
    };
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
        scopes,
        expires_at: chrono::Utc::now().timestamp() + lifetime,
    })
}

pub(crate) fn public_status(id: &str) -> Value {
    match load(id) {
        Ok(c) => {
            json!({"connected":true,"sharing":c.scopes.iter().any(|s|s==DIRECT),"email":c.email,"expiresAt":c.expires_at})
        }
        Err(_) => json!({"connected":false,"sharing":false}),
    }
}

/// A single account lock serializes refresh and logout. Recheck the token after
/// acquiring it so a concurrent 401 cannot rotate the replacement twice.
pub(crate) fn access_token(id: &str, rejected: Option<&str>) -> CommandResult<String> {
    if PAUSED
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "chatgpt_lock_failed")?
        .contains(id)
    {
        return Err("subscription_sharing_usage_limit_exceeded".into());
    }
    let lock = account_lock(id)?;
    let _guard = lock.lock().map_err(|_| "chatgpt_lock_failed")?;
    let _process_guard = process_lock(id)?;
    let old = load(id)?;
    if !old.scopes.iter().any(|s| s == DIRECT) {
        return Err("chatgpt_plan_permission_required".into());
    }
    if old.expires_at > chrono::Utc::now().timestamp() + 180
        && rejected != Some(old.access_token.as_str())
    {
        return Ok(old.access_token);
    }
    let reply = match post_token(&[
        ("grant_type", "refresh_token"),
        ("client_id", &old.client_id),
        ("refresh_token", &old.refresh_token),
        ("resource", API),
    ]) {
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
    if !renewed.scopes.iter().any(|s| s == DIRECT) {
        return Err("chatgpt_plan_permission_required".into());
    }
    Ok(renewed.access_token)
}

pub(crate) fn models(id: &str) -> CommandResult<Value> {
    let token = access_token(id, None)?;
    let result = json_response(
        client()?
            .get(format!("{API}/models"))
            .bearer_auth(token)
            .send()
            .map_err(|_| "chatgpt_models_network_failed")?,
    )?;
    let models=result["models"].as_array().ok_or("chatgpt_models_invalid")?.iter().filter(|m|m["visibility"]=="list").filter_map(|m|Some(json!({"slug":m["slug"].as_str()?,"displayName":m["display_name"].as_str().or(m["slug"].as_str())?}))).collect::<Vec<_>>();
    Ok(json!(models))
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
    let listener = TcpListener::bind("127.0.0.1:1455")
        .or_else(|_| TcpListener::bind("127.0.0.1:0"))
        .map_err(|_| "chatgpt_callback_bind_failed")?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "chatgpt_callback_bind_failed")?;
    let redirect = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener
            .local_addr()
            .map_err(|_| "chatgpt_callback_bind_failed")?
            .port()
    );
    let host_path = root.join("config/chatgpt-host.json");
    let host: Value = if host_path.exists() {
        read_json(&host_path)?
    } else {
        let h = json!({"hostId":format!("urn:uuid:{}",uuid::Uuid::new_v4())});
        write_json(&host_path, &h)?;
        h
    };
    let saved: Value = if registration(root, &id).exists() {
        read_json(&registration(root, &id))?
    } else {
        json!({})
    };
    let client_id = saved["clientId"]
        .as_str()
        .unwrap_or("dynamic_agent_client")
        .to_string();
    let state = random();
    let nonce = random();
    let verifier = random();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = reqwest::Url::parse(&format!("{ISSUER}/api/accounts/authorize"))
        .map_err(|_| "chatgpt_authorize_url_invalid")?;
    {
        let mut q = url.query_pairs_mut();
        q.extend_pairs([
            ("client_id", client_id.as_str()),
            (
                "ext_agent_host_id",
                host["hostId"].as_str().ok_or("chatgpt_host_id_invalid")?,
            ),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPE),
            ("resource", API),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ]);
        if client_id == "dynamic_agent_client" {
            q.append_pair("agent_name_hint", "PDF2Test");
        } else if let Ok(c) = load(&id) {
            if !c.scopes.iter().any(|scope| scope == DIRECT) {
                q.append_pair("prompt", "consent");
            }
            // Hint parsing is only for deciding whether to send an already
            // verified token. New identities always require JWKS validation.
            let live = c
                .id_token
                .split('.')
                .nth(1)
                .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v["exp"].as_i64())
                .is_some_and(|exp| exp > chrono::Utc::now().timestamp() + 60);
            if live {
                q.append_pair("id_token_hint", &c.id_token);
            } else if !c.email.is_empty() {
                q.append_pair("login_hint", &c.email);
            }
        }
    }
    let attempt_id = uuid::Uuid::new_v4().to_string();
    // Retain a disabled draft so a failed code exchange can reuse its issued
    // registration after a restart, without replacing the active connection.
    let mut profiles = crate::llm_profiles::load_profiles(root)?;
    if !profiles.iter().any(|p| p["profileId"] == id) {
        profiles.push(json!({"profileId":id,"name":"ChatGPT","provider":"OpenAiCompatible","baseUrl":API,"model":"","protocol":"responses","authMode":"chatgpt_oauth","temperature":0,"timeoutMs":240000,"forceJson":true,"enabled":false}));
        crate::llm_profiles::save_profiles(root, &profiles)?;
    }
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
        let outcome = listen(
            &attempt, listener, &redirect, &state, &nonce, &verifier, &client_id,
        );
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
    redirect: &str,
    state: &str,
    nonce: &str,
    verifier: &str,
    client_id: &str,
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
            let issued = q.get("client_id").map(|v| v.as_ref()).unwrap_or(client_id);
            if issued == "dynamic_agent_client"
                || issued.is_empty()
                || (client_id != "dynamic_agent_client" && issued != client_id)
            {
                return Err("chatgpt_client_id_mismatch".into());
            }
            // Keep registration even if the one-time code fails to exchange.
            let previous: Value = if registration(&a.root, &a.profile_id).exists() {
                read_json(&registration(&a.root, &a.profile_id))?
            } else {
                json!({})
            };
            write_json(
                &registration(&a.root, &a.profile_id),
                &json!({"clientId":issued,"subject":previous["subject"]}),
            )?;
            let reply = post_token(&[
                ("grant_type", "authorization_code"),
                ("client_id", issued),
                (
                    "code",
                    q.get("code")
                        .map(|v| v.as_ref())
                        .ok_or("chatgpt_code_missing")?,
                ),
                ("code_verifier", verifier),
                ("redirect_uri", redirect),
                ("resource", API),
            ])?;
            let identity = verify_identity(
                reply["id_token"]
                    .as_str()
                    .ok_or("chatgpt_id_token_missing")?,
                issued,
                nonce,
            )?;
            if previous["subject"]
                .as_str()
                .is_some_and(|s| s != identity.sub)
            {
                return Err("chatgpt_identity_mismatch".into());
            }
            let c = credentials(&reply, None, issued, Some(identity))?;
            let lock = account_lock(&a.profile_id)?;
            let _guard = lock.lock().map_err(|_| "chatgpt_lock_failed")?;
            let _process_guard = process_lock(&a.profile_id)?;
            if a.cancelled.load(Ordering::SeqCst) {
                return Err("chatgpt_login_cancelled".into());
            }
            save(&a.profile_id, &c)?;
            clear_pause(&a.profile_id);
            write_json(
                &registration(&a.root, &a.profile_id),
                &json!({"clientId":issued,"subject":c.subject}),
            )?;
            let mut profiles = crate::llm_profiles::load_profiles(&a.root)?;
            let existing = profiles
                .iter()
                .find(|p| p["profileId"] == a.profile_id)
                .cloned();
            profiles.retain(|p| p["profileId"] != a.profile_id);
            let mut profile=existing.unwrap_or_else(||json!({"profileId":a.profile_id,"name":"ChatGPT","provider":"OpenAiCompatible","baseUrl":API,"model":"","protocol":"responses","authMode":"chatgpt_oauth","temperature":0,"timeoutMs":240000,"forceJson":true}));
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
    fn callback_state_registration_retry_and_cancel_are_local_and_isolated() {
        let root = std::env::temp_dir().join(format!("oauth-callback-{}", uuid::Uuid::new_v4()));
        // Occupy the preferred port when available to verify ephemeral fallback.
        let _occupied = TcpListener::bind("127.0.0.1:1455").ok();
        let first = start(&root, None).unwrap();
        let url = reqwest::Url::parse(first["authorizationUrl"].as_str().unwrap()).unwrap();
        let q = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(q["client_id"], "dynamic_agent_client");
        assert_eq!(q["agent_name_hint"], "PDF2Test");
        assert_eq!(q["resource"], API);
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(q["scope"].contains(DIRECT));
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
        returned.query_pairs_mut().extend_pairs([
            ("state", q["state"].as_ref()),
            ("client_id", "issued-test-client"),
        ]);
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
        let saved: Value = read_json(&registration(&root, profile)).unwrap();
        assert_eq!(saved["clientId"], "issued-test-client");
        let second = start(&root, Some(profile.into())).unwrap();
        let url = reqwest::Url::parse(second["authorizationUrl"].as_str().unwrap()).unwrap();
        let q2 = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(q2["client_id"], "issued-test-client");
        assert_eq!(q2["ext_agent_host_id"], q["ext_agent_host_id"]);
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
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn verifies_signature_issuer_audience_expiry_and_nonce() {
        let set: JwkSet =
            serde_json::from_str(include_str!("../test-fixtures/oauth-test-jwks.json")).unwrap();
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!(
            "../test-fixtures/oauth-test-key.pem"
        ))
        .unwrap();
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("synthetic-test-key".into());
        let claims = json!({"sub":"user","email":"test@example.com","nonce":"nonce","aud":"client","iss":ISSUER,"exp":chrono::Utc::now().timestamp()+3600});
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
        assert!(new.scopes.iter().any(|s| s == DIRECT));
        let denied = credentials(
            &json!({"access_token":"a","refresh_token":"r","expires_in":3600,"scope":"openid"}),
            Some(&old),
            "client",
            None,
        )
        .unwrap();
        assert!(!denied.scopes.iter().any(|s| s == DIRECT));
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
            client_id: "client".into(),
            subject: "subject".into(),
            email: "测试@example.com".into(),
            access_token: "A".repeat(8000),
            refresh_token: "R".repeat(4000),
            id_token: "I".repeat(8000),
            scopes: vec![DIRECT.into()],
            expires_at: chrono::Utc::now().timestamp() + 3600,
        };
        let result = (|| {
            save(&id, &c)?;
            assert_eq!(load(&id)?.access_token, c.access_token);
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
