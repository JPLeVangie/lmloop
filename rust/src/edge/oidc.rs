//! OIDC PKCE client, JWKS RS256 ID-token verifier, and HMAC-SHA256 cookie signer.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{Jwk, JwkSet},
};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const OIDC_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OIDC_RESPONSE_BYTES: usize = 128 * 1024;
const TRANSACTION_TTL_SECS: f64 = 600.0;

#[derive(Debug, Clone)]
pub struct OidcError {
    pub message: String,
}

impl OidcError {
    fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }
}

impl std::fmt::Display for OidcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OidcError {}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OidcMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionClaims {
    pub sub: String,
    pub name: String,
    #[serde(default)]
    pub email: String,
    pub csrf: String,
    pub exp: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct PendingTransaction {
    state: String,
    nonce: String,
    verifier: String,
    exp: f64,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    id_token: String,
}

#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    sub: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

pub struct Oidc {
    pub issuer: String,
    pub client_id: String,
    client_secret: String,
    pub public_url: String,
    session_key: Vec<u8>,
    pub session_seconds: u64,
    pub enabled: bool,
    allow_loopback_http: bool,
    http: reqwest::Client,
    metadata_cache: RwLock<Option<OidcMetadata>>,
    jwks_cache: RwLock<Option<JwkSet>>,
}

impl std::fmt::Debug for Oidc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Oidc")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("public_url", &self.public_url)
            .field("session_seconds", &self.session_seconds)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

impl Oidc {
    pub fn new(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        public_url: &str,
        session_secret: &str,
        session_hours: u64,
    ) -> Result<Self, String> {
        Self::build_inner(
            issuer,
            client_id,
            client_secret,
            public_url,
            session_secret,
            session_hours,
            false,
        )
    }

    #[doc(hidden)]
    pub fn with_test_issuer(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        public_url: &str,
        session_secret: &str,
        session_hours: u64,
    ) -> Result<Self, String> {
        Self::build_inner(
            issuer,
            client_id,
            client_secret,
            public_url,
            session_secret,
            session_hours,
            true,
        )
    }

    fn build_inner(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        public_url: &str,
        session_secret: &str,
        session_hours: u64,
        allow_loopback_http: bool,
    ) -> Result<Self, String> {
        let issuer = issuer.trim_end_matches('/').to_owned();
        let public_url = public_url.trim_end_matches('/').to_owned();
        if issuer.is_empty()
            || client_id.is_empty()
            || client_secret.is_empty()
            || public_url.is_empty()
            || session_secret.is_empty()
        {
            return Err("OIDC configuration is incomplete".into());
        }
        validate_endpoint_url(&issuer, allow_loopback_http)?;
        validate_endpoint_url(&public_url, allow_loopback_http)?;
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(OIDC_HTTP_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build OIDC HTTP client: {e}"))?;
        Ok(Self {
            issuer,
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            public_url,
            session_key: session_secret.as_bytes().to_vec(),
            session_seconds: session_hours * 3600,
            enabled: true,
            allow_loopback_http,
            http,
            metadata_cache: RwLock::new(None),
            jwks_cache: RwLock::new(None),
        })
    }

    #[doc(hidden)]
    pub fn set_metadata_for_test(&self, meta: OidcMetadata) {
        if let Ok(mut guard) = self.metadata_cache.write() {
            *guard = Some(meta);
        }
    }

    pub fn callback_url(&self) -> String {
        format!("{}/oauth/callback", self.public_url)
    }

    pub fn sign<T: Serialize>(&self, value: &T) -> Result<String, String> {
        let json = serde_json::to_vec(value).map_err(|e| format!("serialize cookie: {e}"))?;
        let payload = URL_SAFE_NO_PAD.encode(json);
        let mut mac =
            HmacSha256::new_from_slice(&self.session_key).map_err(|_| "invalid hmac key")?;
        mac.update(payload.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        Ok(format!("{payload}.{sig}"))
    }

    pub fn unsign_raw<T: DeserializeOwned>(&self, value: &str) -> Option<T> {
        let (payload, sig) = value.split_once('.')?;
        let sig_bytes = URL_SAFE_NO_PAD.decode(sig).ok()?;
        let mut mac = HmacSha256::new_from_slice(&self.session_key).ok()?;
        mac.update(payload.as_bytes());
        mac.verify_slice(&sig_bytes).ok()?;
        let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
        serde_json::from_slice(&decoded).ok()
    }

    pub fn unsign(&self, value: &str) -> Option<SessionClaims> {
        let claims: SessionClaims = self.unsign_raw(value)?;
        if !claims.exp.is_finite() || claims.exp < now_secs() {
            return None;
        }
        Some(claims)
    }

    pub fn session(&self, cookie: Option<&str>) -> Option<SessionClaims> {
        cookie.and_then(|c| self.unsign(c))
    }

    pub async fn metadata(&self) -> Result<OidcMetadata, OidcError> {
        if let Ok(guard) = self.metadata_cache.read()
            && let Some(meta) = guard.as_ref()
        {
            return Ok(meta.clone());
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let bytes = self.get_bounded(&url).await?;
        let meta: OidcMetadata = serde_json::from_slice(&bytes)
            .map_err(|_| OidcError::new("invalid OIDC discovery metadata"))?;
        if meta.issuer != self.issuer {
            return Err(OidcError::new("OIDC discovery issuer mismatch"));
        }
        validate_endpoint_url(&meta.authorization_endpoint, self.allow_loopback_http)
            .map_err(OidcError::new)?;
        validate_endpoint_url(&meta.token_endpoint, self.allow_loopback_http)
            .map_err(OidcError::new)?;
        validate_endpoint_url(&meta.jwks_uri, self.allow_loopback_http).map_err(OidcError::new)?;
        if let Ok(mut guard) = self.metadata_cache.write() {
            *guard = Some(meta.clone());
        }
        Ok(meta)
    }

    pub async fn begin(&self) -> Result<(String, String), OidcError> {
        let state = random_urlsafe(24).map_err(OidcError::new)?;
        let nonce = random_urlsafe(24).map_err(OidcError::new)?;
        let verifier = random_urlsafe(48).map_err(OidcError::new)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let pending = PendingTransaction {
            state: state.clone(),
            nonce: nonce.clone(),
            verifier,
            exp: now_secs() + TRANSACTION_TTL_SECS,
        };
        let tx = self.sign(&pending).map_err(OidcError::new)?;
        let meta = self.metadata().await?;
        let mut url = Url::parse(&meta.authorization_endpoint)
            .map_err(|_| OidcError::new("invalid authorization_endpoint"))?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid profile email")
            .append_pair("redirect_uri", &self.callback_url())
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok((url.to_string(), tx))
    }

    pub async fn callback(
        &self,
        code: &str,
        state: &str,
        transaction: &str,
    ) -> Result<String, OidcError> {
        let pending: PendingTransaction = self
            .unsign_raw(transaction)
            .ok_or_else(|| OidcError::new("invalid OIDC transaction"))?;
        if !pending.exp.is_finite() || pending.exp < now_secs() {
            return Err(OidcError::new("expired OIDC transaction"));
        }
        if state.is_empty() || !constant_time_eq(state.as_bytes(), pending.state.as_bytes()) {
            return Err(OidcError::new("invalid OIDC state"));
        }
        let meta = self.metadata().await?;
        let params = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.callback_url()),
            ("client_id", &self.client_id),
            ("client_secret", &self.client_secret),
            ("code_verifier", &pending.verifier),
        ];
        let resp = self
            .http
            .post(&meta.token_endpoint)
            .form(&params)
            .send()
            .await
            .map_err(|_| OidcError::new("token endpoint request failed"))?;
        if !resp.status().is_success() {
            return Err(OidcError::new("token endpoint returned error status"));
        }
        let bytes = read_bounded_response(resp).await?;
        let token_resp: TokenResponse = serde_json::from_slice(&bytes)
            .map_err(|_| OidcError::new("invalid token endpoint JSON"))?;
        let claims = self
            .verify_id_token(&token_resp.id_token, &meta.jwks_uri)
            .await?;
        if claims.nonce.is_empty()
            || !constant_time_eq(claims.nonce.as_bytes(), pending.nonce.as_bytes())
        {
            return Err(OidcError::new("invalid OIDC nonce"));
        }
        if claims.sub.is_empty() {
            return Err(OidcError::new("missing OIDC sub"));
        }
        let name = claims
            .name
            .filter(|s| !s.is_empty())
            .or_else(|| claims.preferred_username.filter(|s| !s.is_empty()))
            .unwrap_or_else(|| claims.sub.clone());
        let csrf = random_urlsafe(24).map_err(OidcError::new)?;
        let session = SessionClaims {
            sub: claims.sub,
            name,
            email: claims.email.unwrap_or_default(),
            csrf,
            exp: now_secs() + self.session_seconds as f64,
        };
        self.sign(&session).map_err(OidcError::new)
    }

    async fn verify_id_token(
        &self,
        id_token: &str,
        jwks_uri: &str,
    ) -> Result<IdTokenClaims, OidcError> {
        let header =
            decode_header(id_token).map_err(|_| OidcError::new("invalid id_token header"))?;
        if header.alg != Algorithm::RS256 {
            return Err(OidcError::new("unsupported id_token algorithm"));
        }
        let kid = header.kid.as_deref();
        let jwk = self.find_jwk(jwks_uri, kid).await?;
        let key = DecodingKey::from_jwk(&jwk).map_err(|_| OidcError::new("invalid JWK"))?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.client_id]);
        validation.set_issuer(&[&self.issuer]);
        validation.validate_exp = true;
        validation.leeway = 0;
        let data = decode::<IdTokenClaims>(id_token, &key, &validation)
            .map_err(|_| OidcError::new("id_token verification failed"))?;
        Ok(data.claims)
    }

    async fn find_jwk(&self, jwks_uri: &str, kid: Option<&str>) -> Result<Jwk, OidcError> {
        if let Ok(guard) = self.jwks_cache.read()
            && let Some(jwks) = guard.as_ref()
            && let Some(jwk) = select_jwk(jwks, kid)
        {
            return Ok(jwk);
        }
        // Cache miss or unknown kid: refresh JWKS once.
        let bytes = self.get_bounded(jwks_uri).await?;
        let jwks: JwkSet =
            serde_json::from_slice(&bytes).map_err(|_| OidcError::new("invalid JWKS JSON"))?;
        let found = select_jwk(&jwks, kid);
        if let Ok(mut guard) = self.jwks_cache.write() {
            *guard = Some(jwks);
        }
        found.ok_or_else(|| OidcError::new("no matching JWK for id_token"))
    }

    async fn get_bounded(&self, url: &str) -> Result<Vec<u8>, OidcError> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|_| OidcError::new("OIDC HTTP request failed"))?;
        if !resp.status().is_success() {
            return Err(OidcError::new("OIDC endpoint returned error status"));
        }
        read_bounded_response(resp).await
    }
}

fn select_jwk(jwks: &JwkSet, kid: Option<&str>) -> Option<Jwk> {
    if let Some(kid) = kid {
        return jwks.find(kid).cloned();
    }
    if jwks.keys.len() == 1 {
        return jwks.keys.first().cloned();
    }
    None
}

async fn read_bounded_response(mut resp: reqwest::Response) -> Result<Vec<u8>, OidcError> {
    if let Some(len) = resp.content_length()
        && len > MAX_OIDC_RESPONSE_BYTES as u64
    {
        return Err(OidcError::new("OIDC response exceeds size limit"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| OidcError::new("OIDC response read failed"))?
    {
        if buf.len() + chunk.len() > MAX_OIDC_RESPONSE_BYTES {
            return Err(OidcError::new("OIDC response exceeds size limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn validate_endpoint_url(raw: &str, allow_loopback_http: bool) -> Result<(), String> {
    let url = Url::parse(raw).map_err(|_| format!("invalid URL: {raw}"))?;
    if url.scheme() == "https" {
        return Ok(());
    }
    if allow_loopback_http
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
    {
        return Ok(());
    }
    Err(format!("OIDC endpoint must use https://: {raw}"))
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn random_urlsafe(num_bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf).map_err(|e| format!("random generation failed: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

pub(crate) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
