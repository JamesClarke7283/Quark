// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! "Sign in with ChatGPT": the authorisation-code flow with PKCE against
//! OpenAI's accounts service, as a dynamically registered, user-owned client.
//!
//! The first sign-in asks for a client to be registered
//! (`client_id=dynamic_agent_client`); the issued client id comes back on the
//! callback and is used from then on. The browser returns to a listener on a
//! random loopback port. Tokens are exchanged, the ID token is verified
//! against the issuer's keys, and the granted scopes must include token
//! sharing, without which the tokens cannot be used for model requests.

use std::{collections::HashMap, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{digest, rand::SecureRandom, signature};
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::{net::HttpClients, providers::OAuthCredential, store::now_ms};

/// The client id that asks for a client to be registered.
const REGISTRATION_CLIENT_ID: &str = "dynamic_agent_client";
const AGENT_NAME: &str = "Quark";
/// Without this scope the tokens are not accepted for model requests.
const TOKEN_SHARING_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// What users are told when a refresh token is no longer accepted.
pub(crate) const EXPIRED: &str = "This ChatGPT sign-in has expired or was revoked. Connect again.";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Where the accounts service and the API live. Tests point both at a mock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthConfig {
    pub issuer: String,
    /// The API the tokens are for (`resource`), also the base URL of model
    /// requests.
    pub resource: String,
}

impl OAuthConfig {
    fn token_url(&self) -> String {
        format!("{}/api/accounts/oauth/token", self.issuer)
    }

    fn revoke_url(&self) -> String {
        format!("{}/api/accounts/oauth/revoke", self.issuer)
    }

    fn jwks_url(&self) -> String {
        format!("{}/.well-known/jwks.json", self.issuer)
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

struct Pkce {
    verifier: String,
    challenge: String,
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    // The system's random source failing leaves no way to sign in safely;
    // the attempt then fails at the state comparison instead of going on
    // with predictable values.
    if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
        log::error!("the system's random number source failed");
    }
    bytes
}

fn random_value() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

fn generate_pkce() -> Pkce {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let verifier: String = random_bytes::<43>()
        .iter()
        .map(|byte| CHARS[usize::from(*byte) % CHARS.len()] as char)
        .collect();
    let challenge = URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

fn authorize_url(
    config: &OAuthConfig,
    redirect: &str,
    pkce: &Pkce,
    state: &str,
    nonce: &str,
    saved_client: Option<&str>,
    host_id: &str,
) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("client_id", saved_client.unwrap_or(REGISTRATION_CLIENT_ID));
    if saved_client.is_none() {
        query.append_pair("agent_name_hint", AGENT_NAME);
    }
    query
        .append_pair("ext_agent_host_id", host_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect)
        .append_pair("scope", SCOPES)
        .append_pair("resource", &config.resource)
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", &pkce.challenge);
    format!(
        "{}/api/accounts/authorize?{}",
        config.issuer,
        query.finish()
    )
}

/// A sign-in that waits for the browser to come back.
pub(crate) struct Attempt {
    /// The page to open in the user's browser.
    pub url: String,
    listener: TcpListener,
    redirect: String,
    pkce: Pkce,
    state: String,
    nonce: String,
    saved_client: Option<String>,
}

/// Start a sign-in: open the loopback listener and build the URL to visit.
/// `saved_client` is the client id of an earlier sign-in of this provider.
pub(crate) async fn begin(
    config: &OAuthConfig,
    saved_client: Option<String>,
    host_id: &str,
) -> Result<Attempt, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("Could not listen for the sign-in to return: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("Could not listen for the sign-in to return: {error}"))?
        .port();
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let pkce = generate_pkce();
    let state = random_value();
    let nonce = random_value();
    let url = authorize_url(
        config,
        &redirect,
        &pkce,
        &state,
        &nonce,
        saved_client.as_deref(),
        host_id,
    );
    Ok(Attempt {
        url,
        listener,
        redirect,
        pkce,
        state,
        nonce,
        saved_client,
    })
}

impl Attempt {
    /// Wait for the browser's callback, exchange the code and check what
    /// comes back. The browser is shown the outcome.
    pub(crate) async fn complete(
        self,
        config: &OAuthConfig,
        http: &HttpClients,
    ) -> Result<OAuthCredential, String> {
        loop {
            let (mut socket, _) = self
                .listener
                .accept()
                .await
                .map_err(|error| format!("The sign-in could not return to Quark: {error}"))?;
            let Some(target) = read_target(&mut socket).await else {
                continue;
            };
            let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
                continue;
            };
            if url.path() != "/auth/callback" {
                respond(&mut socket, 404, "text/plain; charset=utf-8", "Not found").await;
                continue;
            }
            let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
            if let Some(error) = params
                .get("error_description")
                .or_else(|| params.get("error"))
            {
                respond(&mut socket, 400, HTML, &page(Some(error))).await;
                return Err(error.clone());
            }
            let code = params.get("code").filter(|code| !code.is_empty());
            let Some(code) = code.filter(|_| params.get("state") == Some(&self.state)) else {
                let message = if code.is_some() {
                    "Invalid OAuth state"
                } else {
                    "Missing authorization code"
                };
                respond(&mut socket, 400, HTML, &page(Some(message))).await;
                return Err(message.to_owned());
            };
            let outcome = self
                .exchange(
                    config,
                    http,
                    code,
                    params.get("client_id").map(String::as_str),
                )
                .await;
            match &outcome {
                Ok(_) => respond(&mut socket, 200, HTML, &page(None)).await,
                Err(error) => respond(&mut socket, 400, HTML, &page(Some(error))).await,
            }
            return outcome;
        }
    }

    async fn exchange(
        &self,
        config: &OAuthConfig,
        http: &HttpClients,
        code: &str,
        returned_client: Option<&str>,
    ) -> Result<OAuthCredential, String> {
        // A repeated sign-in may leave the client id out; the one the
        // attempt started with is used then.
        if let (Some(saved), Some(returned)) = (self.saved_client.as_deref(), returned_client)
            && saved != returned
        {
            return Err(
                "ChatGPT returned a different client than this connection. Connect again.".into(),
            );
        }
        let client_id = self
            .saved_client
            .as_deref()
            .or(returned_client)
            .filter(|client| !client.is_empty())
            .ok_or("ChatGPT sign-in did not return a client ID. Connect again.")?;
        let tokens = token_request(
            http,
            &config.token_url(),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", code),
                ("code_verifier", &self.pkce.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", &config.resource),
            ],
            None,
        )
        .await?;
        let granted = tokens.scope.as_deref().unwrap_or("");
        if !granted.split(' ').any(|scope| scope == TOKEN_SHARING_SCOPE) {
            return Err(
                "ChatGPT sign-in finished without token sharing. Sign in again and allow \
                        token sharing, or add OpenAI as a provider with an API key."
                    .into(),
            );
        }
        let id_token = tokens
            .id_token
            .as_deref()
            .ok_or("ChatGPT sign-in did not return an ID token.")?;
        let claims = verify_id_token(config, http, id_token, client_id, &self.nonce)
            .await
            .map_err(|reason| {
                log::warn!("the ID token of a ChatGPT sign-in was rejected: {reason}");
                format!("ChatGPT sign-in returned an invalid ID token ({reason}).")
            })?;
        let account = claims
            .get("email")
            .and_then(Value::as_str)
            .filter(|email| !email.is_empty())
            .map(str::to_owned);
        credential(tokens, client_id, None, account)
    }
}

fn credential(
    tokens: TokenResponse,
    client_id: &str,
    previous: Option<&OAuthCredential>,
    account: Option<String>,
) -> Result<OAuthCredential, String> {
    let refresh_token = tokens
        .refresh_token
        .filter(|token| !token.is_empty())
        .or_else(|| previous.map(|previous| previous.refresh_token.clone()))
        .ok_or("ChatGPT sign-in did not return a refresh token.")?;
    let scopes = match tokens.scope.as_deref() {
        Some(scope) => scope
            .split(' ')
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .collect(),
        None => previous
            .map(|previous| previous.scopes.clone())
            .unwrap_or_default(),
    };
    Ok(OAuthCredential {
        access_token: tokens.access_token,
        refresh_token,
        expires_ms: now_ms().saturating_add(tokens.expires_in.unwrap_or(3600).saturating_mul(1000)),
        client_id: client_id.to_owned(),
        scopes,
        account: account.or_else(|| previous.and_then(|previous| previous.account.clone())),
    })
}

/// Trade the refresh token for new tokens.
pub(crate) async fn refresh(
    config: &OAuthConfig,
    http: &HttpClients,
    current: &OAuthCredential,
) -> Result<OAuthCredential, String> {
    if current.client_id.is_empty() {
        return Err("This ChatGPT connection has no registered client ID. Connect again.".into());
    }
    let tokens = token_request(
        http,
        &config.token_url(),
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &current.client_id),
            ("refresh_token", &current.refresh_token),
            ("resource", &config.resource),
        ],
        Some(EXPIRED),
    )
    .await?;
    credential(tokens, &current.client_id, Some(current), None)
}

/// Tell the issuer to forget the refresh token. Best effort: signing out
/// locally works whether or not this succeeds.
pub(crate) async fn revoke(config: &OAuthConfig, http: &HttpClients, credential: &OAuthCredential) {
    if credential.client_id.is_empty() || credential.refresh_token.is_empty() {
        return;
    }
    let url = config.revoke_url();
    let request = http
        .for_url(&url)
        .post(&url)
        .form(&[
            ("token", credential.refresh_token.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", credential.client_id.as_str()),
        ])
        .send();
    match tokio::time::timeout(Duration::from_secs(5), request).await {
        Ok(Ok(response)) if response.status().is_success() => {}
        Ok(Ok(response)) => log::warn!("revoking a ChatGPT sign-in failed: {}", response.status()),
        Ok(Err(error)) => log::warn!("revoking a ChatGPT sign-in failed: {error}"),
        Err(_) => log::warn!("revoking a ChatGPT sign-in timed out"),
    }
}

async fn token_request(
    http: &HttpClients,
    url: &str,
    form: &[(&str, &str)],
    rejected: Option<&str>,
) -> Result<TokenResponse, String> {
    let request = http.for_url(url).post(url).form(form).send();
    let response = match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
        Err(_) => return Err("The ChatGPT sign-in service did not answer in time.".into()),
        Ok(Err(error)) => {
            return Err(format!(
                "Could not reach the ChatGPT sign-in service: {}",
                crate::error::error_chain(&error)
            ));
        }
        Ok(Ok(response)) => response,
    };
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let invalid_grant = serde_json::from_str::<Value>(&body)
            .ok()
            .is_some_and(|body| body.get("error").and_then(Value::as_str) == Some("invalid_grant"));
        return Err(match rejected {
            Some(rejected) if invalid_grant => rejected.to_owned(),
            _ => format!("The ChatGPT sign-in service refused the request ({status})."),
        });
    }
    serde_json::from_str(&body).map_err(|_| {
        "The ChatGPT sign-in service sent a response that could not be read.".to_owned()
    })
}

/// Check the ID token: RS256 signature by one of the issuer's keys, issuer,
/// audience, expiry, subject and the nonce of this attempt. Returns its
/// claims.
async fn verify_id_token(
    config: &OAuthConfig,
    http: &HttpClients,
    token: &str,
    client_id: &str,
    nonce: &str,
) -> Result<Value, String> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("it is not a signed token".into());
    };
    let decode = |part: &str| {
        URL_SAFE_NO_PAD
            .decode(part.trim_end_matches('='))
            .map_err(|_| "it is malformed".to_owned())
    };
    let header_json: Value =
        serde_json::from_slice(&decode(header)?).map_err(|_| "its header is malformed")?;
    if header_json.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("it is not signed with RS256".into());
    }
    let kid = header_json.get("kid").and_then(Value::as_str);
    let signature_bytes = decode(signature)?;
    let signed = &token[..header.len() + 1 + payload.len()];

    let url = config.jwks_url();
    let request = http.for_url(&url).get(&url).send();
    let keys: Value = match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
        Ok(Ok(response)) if response.status().is_success() => response
            .json()
            .await
            .map_err(|_| "the issuer's keys could not be read".to_owned())?,
        _ => return Err("the issuer's keys could not be fetched".into()),
    };
    let keys = keys
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let verified = keys
        .iter()
        .filter(|key| key.get("kty").and_then(Value::as_str) == Some("RSA"))
        .filter(|key| match kid {
            Some(kid) => key.get("kid").and_then(Value::as_str) == Some(kid),
            None => true,
        })
        .any(|key| {
            let component = |name: &str| {
                key.get(name)
                    .and_then(Value::as_str)
                    .and_then(|text| URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok())
            };
            let (Some(n), Some(e)) = (component("n"), component("e")) else {
                return false;
            };
            signature::RsaPublicKeyComponents { n: &n, e: &e }
                .verify(
                    &signature::RSA_PKCS1_2048_8192_SHA256,
                    signed.as_bytes(),
                    &signature_bytes,
                )
                .is_ok()
        });
    if !verified {
        return Err("its signature does not match the issuer's keys".into());
    }

    let claims: Value =
        serde_json::from_slice(&decode(payload)?).map_err(|_| "its claims are malformed")?;
    if claims.get("iss").and_then(Value::as_str) != Some(config.issuer.as_str()) {
        return Err("it comes from a different issuer".into());
    }
    let audience_matches = match claims.get("aud") {
        Some(Value::String(audience)) => audience == client_id,
        Some(Value::Array(audiences)) => audiences
            .iter()
            .any(|audience| audience.as_str() == Some(client_id)),
        _ => false,
    };
    if !audience_matches {
        return Err("it was issued to a different client".into());
    }
    let expires = claims
        .get("exp")
        .and_then(Value::as_f64)
        .ok_or("it has no expiry")?;
    if expires * 1000.0 <= now_ms() as f64 {
        return Err("it has expired".into());
    }
    if !claims
        .get("sub")
        .and_then(Value::as_str)
        .is_some_and(|subject| !subject.trim().is_empty())
    {
        return Err("it names no subject".into());
    }
    match claims.get("nonce").and_then(Value::as_str) {
        Some(found) if found == nonce => Ok(claims),
        Some(_) => Err("its nonce does not match this sign-in attempt".into()),
        None => Err("it has no nonce".into()),
    }
}

const HTML: &str = "text/html; charset=utf-8";

/// The request target (`/auth/callback?…`) of an HTTP request.
async fn read_target(socket: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(2048);
    let read = async {
        let mut chunk = [0u8; 2048];
        while !buffer.windows(4).any(|window| window == b"\r\n\r\n") && buffer.len() < 16 * 1024 {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
    let head = String::from_utf8_lossy(&buffer);
    let mut words = head.lines().next()?.split(' ');
    match (words.next(), words.next()) {
        (Some("GET"), Some(target)) if target.starts_with('/') => Some(target.to_owned()),
        _ => None,
    }
}

async fn respond(socket: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The page the browser shows when the sign-in returns: self-contained, no
/// scripts.
fn page(error: Option<&str>) -> String {
    let (title, text) = match error {
        None => (
            "Signed in to ChatGPT".to_owned(),
            "You can close this tab and return to Quark.".to_owned(),
        ),
        Some(error) => ("Sign-in failed".to_owned(), escape(error)),
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\"><title>{title} – Quark</title>\
         <style>body{{font:16px/1.5 system-ui,sans-serif;margin:0;min-height:100vh;display:grid;\
         place-items:center}}main{{max-width:28rem;padding:2rem;text-align:center}}\
         h1{{font-size:1.5rem;margin:0 0 .5rem}}p{{margin:0;opacity:.8}}</style></head>\
         <body><main><h1>{title}</h1><p>{text}</p></main></body></html>"
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{MockServer, Reply};
    use rsa::{
        pkcs1v15::SigningKey,
        sha2::Sha256,
        signature::{SignatureEncoding, Signer},
        traits::PublicKeyParts,
    };
    use serde_json::json;

    /// A throw-away issuer key.
    pub(crate) struct IssuerKey {
        key: rsa::PrivateKey,
    }

    impl IssuerKey {
        pub(crate) fn new() -> Self {
            let mut rng = rand::rng();
            Self {
                key: rsa::PrivateKey::new(&mut rng, 2048).expect("an RSA key"),
            }
        }

        pub(crate) fn jwks(&self) -> Value {
            let public = self.key.to_public_key();
            json!({ "keys": [{
                "kty": "RSA", "kid": "test-key", "alg": "RS256", "use": "sig",
                "n": URL_SAFE_NO_PAD.encode(public.n().to_be_bytes_trimmed_vartime()),
                "e": URL_SAFE_NO_PAD.encode(public.e().to_be_bytes_trimmed_vartime()),
            }] })
        }

        pub(crate) fn sign(&self, claims: &Value) -> String {
            let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT","kid":"test-key"}"#);
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
            let signed = format!("{header}.{payload}");
            let signature = SigningKey::<Sha256>::new(self.key.clone()).sign(signed.as_bytes());
            format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
        }
    }

    pub(crate) fn config(server: &MockServer) -> OAuthConfig {
        OAuthConfig {
            issuer: server.url(""),
            resource: server.url("/v1"),
        }
    }

    pub(crate) fn claims(config: &OAuthConfig, client: &str, nonce: &str) -> Value {
        json!({
            "iss": config.issuer, "aud": client, "sub": "user-1", "nonce": nonce,
            "exp": now_ms() / 1000 + 600, "email": "ada@example.org",
        })
    }

    /// Play the browser: visit the callback with `query` and return the page.
    pub(crate) async fn visit(redirect: &str, query: &str) -> (u16, String) {
        let address = redirect
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        let mut socket = TcpStream::connect(address).await.unwrap();
        let request = format!("GET /auth/callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        let status = response.split(' ').nth(1).unwrap().parse().unwrap();
        (status, response)
    }

    pub(crate) fn query_of(url: &str) -> HashMap<String, String> {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[test]
    fn the_authorisation_url_asks_for_what_the_flow_needs() {
        let config = OAuthConfig {
            issuer: "https://auth.example".into(),
            resource: "https://api.example/v1".into(),
        };
        let pkce = generate_pkce();
        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(
            pkce.challenge,
            URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, pkce.verifier.as_bytes()))
        );
        let first = authorize_url(
            &config,
            "http://127.0.0.1:1/auth/callback",
            &pkce,
            "st",
            "no",
            None,
            "urn:uuid:h",
        );
        assert!(first.starts_with("https://auth.example/api/accounts/authorize?client_id=dynamic_agent_client&agent_name_hint=Quark&"));
        let query = query_of(&first);
        assert_eq!(query["ext_agent_host_id"], "urn:uuid:h");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["redirect_uri"], "http://127.0.0.1:1/auth/callback");
        assert_eq!(query["scope"], SCOPES);
        assert_eq!(query["resource"], "https://api.example/v1");
        assert_eq!(query["state"], "st");
        assert_eq!(query["nonce"], "no");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["code_challenge"], pkce.challenge);
        let again = query_of(&authorize_url(
            &config,
            "http://x",
            &pkce,
            "s",
            "n",
            Some("client-7"),
            "h",
        ));
        assert_eq!(again["client_id"], "client-7");
        assert!(!again.contains_key("agent_name_hint"));
        assert_ne!(random_value(), random_value());
    }

    #[tokio::test]
    async fn a_sign_in_exchanges_the_code_and_verifies_the_id_token() {
        let server = MockServer::start().await;
        let config = config(&server);
        let key = IssuerKey::new();
        let http = HttpClients::new(&Default::default());
        server.always("/.well-known/jwks.json", Reply::json(200, key.jwks()));

        let attempt = begin(&config, None, "urn:uuid:host").await.unwrap();
        let query = query_of(&attempt.url);
        let redirect = query["redirect_uri"].clone();
        server.enqueue(
            "/api/accounts/oauth/token",
            Reply::json(200, json!({
                "access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600,
                "scope": SCOPES, "id_token": key.sign(&claims(&config, "client-9", &query["nonce"])),
            })),
        );
        let state = query["state"].clone();
        let browser = tokio::spawn({
            let redirect = redirect.clone();
            async move {
                // A stray request does not end the attempt.
                let mut socket = TcpStream::connect(
                    redirect
                        .trim_start_matches("http://")
                        .split('/')
                        .next()
                        .unwrap(),
                )
                .await
                .unwrap();
                socket
                    .write_all(b"GET /favicon.ico HTTP/1.1\r\n\r\n")
                    .await
                    .unwrap();
                let mut reply = String::new();
                socket.read_to_string(&mut reply).await.unwrap();
                assert!(reply.starts_with("HTTP/1.1 404"));
                visit(
                    &redirect,
                    &format!("code=the-code&state={state}&client_id=client-9"),
                )
                .await
            }
        });
        let credential = attempt.complete(&config, &http).await.unwrap();
        let (status, body) = browser.await.unwrap();
        assert_eq!(status, 200);
        assert!(body.contains("Signed in to ChatGPT") && !body.contains("<script"));
        assert_eq!(credential.access_token, "access-1");
        assert_eq!(credential.refresh_token, "refresh-1");
        assert_eq!(credential.client_id, "client-9");
        assert_eq!(credential.account.as_deref(), Some("ada@example.org"));
        assert!(
            credential
                .scopes
                .iter()
                .any(|scope| scope == TOKEN_SHARING_SCOPE)
        );
        assert!(credential.expires_ms > now_ms() + 3_000_000);
        let form = server.requests_to("/api/accounts/oauth/token")[0].form();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["client_id"], "client-9");
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["redirect_uri"], redirect);
        assert_eq!(form["resource"], config.resource);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(digest::digest(
                &digest::SHA256,
                form["code_verifier"].as_bytes()
            )),
            query["code_challenge"]
        );

        // Refreshing keeps what the answer leaves out; revoking names the token.
        server.enqueue(
            "/api/accounts/oauth/token",
            Reply::json(200, json!({ "access_token": "access-2", "expires_in": 60 })),
        );
        let refreshed = refresh(&config, &http, &credential).await.unwrap();
        assert_eq!(refreshed.access_token, "access-2");
        assert_eq!(refreshed.refresh_token, "refresh-1");
        assert_eq!(refreshed.scopes, credential.scopes);
        assert_eq!(refreshed.account, credential.account);
        let form = server.requests_to("/api/accounts/oauth/token")[1].form();
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "refresh-1");
        server.enqueue(
            "/api/accounts/oauth/token",
            Reply::json(400, json!({ "error": "invalid_grant" })),
        );
        assert_eq!(
            refresh(&config, &http, &credential).await.unwrap_err(),
            EXPIRED
        );
        server.enqueue(
            "/api/accounts/oauth/token",
            Reply::json(500, json!({ "error": "server_error" })),
        );
        assert!(
            refresh(&config, &http, &credential)
                .await
                .unwrap_err()
                .contains("500")
        );
        server.enqueue("/api/accounts/oauth/revoke", Reply::json(200, json!({})));
        revoke(&config, &http, &credential).await;
        let form = server.requests_to("/api/accounts/oauth/revoke")[0].form();
        assert_eq!(form["token"], "refresh-1");
        assert_eq!(form["token_type_hint"], "refresh_token");
        assert_eq!(form["client_id"], "client-9");
    }

    /// Run a sign-in whose token answer is built by `tokens` from the
    /// attempt's nonce, and whose callback carries `query` (with the state
    /// appended when `with_state`).
    async fn failing(
        saved_client: Option<&str>,
        callback: &str,
        with_state: bool,
        tokens: impl FnOnce(&OAuthConfig, &IssuerKey, &str) -> Value,
    ) -> (String, u16) {
        let server = MockServer::start().await;
        let config = config(&server);
        let key = IssuerKey::new();
        let http = HttpClients::new(&Default::default());
        server.always("/.well-known/jwks.json", Reply::json(200, key.jwks()));
        let attempt = begin(&config, saved_client.map(str::to_owned), "urn:uuid:host")
            .await
            .unwrap();
        let query = query_of(&attempt.url);
        server.enqueue(
            "/api/accounts/oauth/token",
            Reply::json(200, tokens(&config, &key, &query["nonce"])),
        );
        let mut callback = callback.to_owned();
        if with_state {
            callback.push_str(&format!("&state={}", query["state"]));
        }
        let redirect = query["redirect_uri"].clone();
        let browser = tokio::spawn(async move { visit(&redirect, &callback).await });
        let error = attempt.complete(&config, &http).await.unwrap_err();
        (error, browser.await.unwrap().0)
    }

    #[tokio::test]
    async fn sign_ins_that_do_not_check_out_are_refused() {
        let good = |config: &OAuthConfig, key: &IssuerKey, claims: Value| {
            let _ = config;
            json!({ "access_token": "a", "refresh_token": "r", "scope": SCOPES, "id_token": key.sign(&claims) })
        };
        // The user said no.
        let (error, status) = failing(
            None,
            "error=access_denied&error_description=Nope",
            false,
            |_, _, _| json!({}),
        )
        .await;
        assert_eq!((error.as_str(), status), ("Nope", 400));
        // Someone else's callback.
        let (error, _) = failing(None, "code=c&state=forged", false, |_, _, _| json!({})).await;
        assert_eq!(error, "Invalid OAuth state");
        let (error, _) = failing(None, "nothing=here", true, |_, _, _| json!({})).await;
        assert_eq!(error, "Missing authorization code");
        // No client id on a first sign-in; a different one on a later sign-in.
        let (error, _) = failing(None, "code=c", true, |_, _, _| json!({})).await;
        assert!(error.contains("did not return a client ID"), "{error}");
        let (error, _) = failing(Some("mine"), "code=c&client_id=other", true, |_, _, _| {
            json!({})
        })
        .await;
        assert!(error.contains("different client"), "{error}");
        // Token sharing was not granted.
        let (error, _) = failing(None, "code=c&client_id=cl", true, |config, key, nonce| {
            let mut tokens = good(config, key, claims(config, "cl", nonce));
            tokens["scope"] = json!("openid profile");
            tokens
        })
        .await;
        assert!(error.contains("without token sharing"), "{error}");
        // ID tokens: wrong nonce, wrong audience, expired, wrong issuer, bad signature.
        let (error, status) = failing(None, "code=c&client_id=cl", true, |config, key, _| {
            good(config, key, claims(config, "cl", "another-nonce"))
        })
        .await;
        assert!(
            error.contains("invalid ID token") && error.contains("nonce"),
            "{error}"
        );
        assert_eq!(status, 400);
        let (error, _) = failing(None, "code=c&client_id=cl", true, |config, key, nonce| {
            good(config, key, claims(config, "someone-else", nonce))
        })
        .await;
        assert!(error.contains("different client"), "{error}");
        let (error, _) = failing(None, "code=c&client_id=cl", true, |config, key, nonce| {
            let mut claims = claims(config, "cl", nonce);
            claims["exp"] = json!(now_ms() / 1000 - 10);
            good(config, key, claims)
        })
        .await;
        assert!(error.contains("expired"), "{error}");
        let (error, _) = failing(None, "code=c&client_id=cl", true, |config, key, nonce| {
            let mut claims = claims(config, "cl", nonce);
            claims["iss"] = json!("https://evil.example");
            good(config, key, claims)
        })
        .await;
        assert!(error.contains("issuer"), "{error}");
        let (error, _) = failing(None, "code=c&client_id=cl", true, |config, _, nonce| {
            let stranger = IssuerKey::new();
            good(config, &stranger, claims(config, "cl", nonce))
        })
        .await;
        assert!(error.contains("signature"), "{error}");
    }
}
