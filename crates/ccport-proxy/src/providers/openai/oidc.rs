use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{self, UnparsedPublicKey};
use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

use crate::ProxyError;

const MAX_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Clone, Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
}

#[derive(Clone, Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
    #[serde(default)]
    jku: Option<String>,
    #[serde(default)]
    x5u: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Audience,
    #[serde(default)]
    azp: Option<String>,
    exp: u64,
    nonce: String,
    sub: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Debug)]
pub(crate) struct VerifiedIdToken {
    pub sub: String,
}

#[derive(Clone)]
pub(crate) struct OidcVerifier {
    issuer: String,
    jwks_uri: Url,
    client: reqwest::Client,
    keys: Arc<Mutex<KeyCache>>,
}

#[derive(Default)]
struct KeyCache {
    cached: Option<(Instant, Jwks)>,
    last_miss: Option<(Instant, String)>,
}

impl OidcVerifier {
    pub(crate) fn new(
        issuer: &str,
        jwks_uri: Url,
        client: reqwest::Client,
    ) -> Result<Self, ProxyError> {
        let issuer_url = Url::parse(issuer).map_err(|_| ProxyError::AuthenticationFailed)?;
        let issuer_ok = same_auth_origin(&issuer_url) || cfg!(test) && is_loopback(&issuer_url);
        let jwks_ok = same_auth_origin(&jwks_uri) || cfg!(test) && is_loopback(&jwks_uri);
        if !issuer_ok || !jwks_ok {
            return Err(ProxyError::AuthenticationFailed);
        }
        Ok(Self {
            issuer: issuer.to_owned(),
            jwks_uri,
            client,
            keys: Arc::new(Mutex::new(KeyCache::default())),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn verify(
        &self,
        token: &str,
        client_id: &str,
        nonce: &str,
    ) -> Result<VerifiedIdToken, ProxyError> {
        self.verify_with_stage(token, client_id, nonce)
            .await
            .map_err(|_| ProxyError::AuthenticationFailed)
    }

    pub(crate) async fn verify_with_stage(
        &self,
        token: &str,
        client_id: &str,
        nonce: &str,
    ) -> Result<VerifiedIdToken, &'static str> {
        let mut pieces = token.split('.');
        let (Some(header_part), Some(claims_part), Some(signature_part), None) =
            (pieces.next(), pieces.next(), pieces.next(), pieces.next())
        else {
            return Err("id_token_format_invalid");
        };
        let header: Header = decode_json(header_part).map_err(|_| "id_token_header_invalid")?;
        if header.alg != "RS256"
            || header.kid.is_empty()
            || header.kid.len() > 128
            || header.jku.is_some()
            || header.x5u.is_some()
        {
            return Err("id_token_header_rejected");
        }
        let claims: Claims = decode_json(claims_part).map_err(|_| "id_token_claims_invalid")?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| "id_token_clock_error")?
            .as_secs();
        if claims.iss != self.issuer {
            return Err("id_token_issuer_mismatch");
        }
        if claims.exp <= now {
            return Err("id_token_expired");
        }
        if claims.nonce != nonce {
            return Err("id_token_nonce_mismatch");
        }
        if claims.sub.trim().is_empty() {
            return Err("id_token_subject_missing");
        }
        let audience_matches = match &claims.aud {
            Audience::One(aud) => aud == client_id,
            Audience::Many(aud) => {
                aud.iter().any(|aud| aud == client_id)
                    && (aud.len() == 1 || claims.azp.as_deref() == Some(client_id))
            }
        };
        if !audience_matches || claims.azp.as_deref().is_some_and(|azp| azp != client_id) {
            return Err("id_token_audience_mismatch");
        }
        let keys = self
            .keys_for(&header.kid)
            .await
            .map_err(|_| "jwks_fetch_failed")?;
        let (n_b64, e_b64) = unique_key(&keys, &header.kid).map_err(|_| "jwks_key_not_found")?;
        let n = URL_SAFE_NO_PAD
            .decode(n_b64)
            .map_err(|_| "jwks_modulus_invalid")?;
        let e = URL_SAFE_NO_PAD
            .decode(e_b64)
            .map_err(|_| "jwks_exponent_invalid")?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature_part)
            .map_err(|_| "id_token_signature_encoding_invalid")?;
        let signed = format!("{header_part}.{claims_part}");
        UnparsedPublicKey::new(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            &rsa_public_key(&n, &e).map_err(|_| "jwks_rsa_key_invalid")?,
        )
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| "id_token_signature_invalid")?;
        Ok(VerifiedIdToken { sub: claims.sub })
    }

    async fn keys_for(&self, kid: &str) -> Result<Jwks, ProxyError> {
        let mut guard = self.keys.lock().await;
        if let Some((fetched, set)) = &guard.cached
            && fetched.elapsed() < Duration::from_secs(300)
            && set.keys.iter().any(|key| key.kid.as_deref() == Some(kid))
        {
            return Ok(set.clone());
        }
        if guard
            .last_miss
            .as_ref()
            .is_some_and(|(at, missing)| missing == kid && at.elapsed() < Duration::from_secs(10))
        {
            return Err(ProxyError::AuthenticationFailed);
        }
        guard.last_miss = Some((Instant::now(), kid.to_owned()));
        let response = self
            .client
            .get(self.jwks_uri.clone())
            .send()
            .await
            .map_err(|_| ProxyError::AuthenticationFailed)?;
        if !response.status().is_success() {
            return Err(ProxyError::AuthenticationFailed);
        }
        let bytes = read_bounded(response).await?;
        let set: Jwks =
            serde_json::from_slice(&bytes).map_err(|_| ProxyError::AuthenticationFailed)?;
        if set.keys.len() > 64 {
            return Err(ProxyError::AuthenticationFailed);
        }
        guard.cached = Some((Instant::now(), set.clone()));
        Ok(set)
    }
}

async fn read_bounded(response: reqwest::Response) -> Result<Vec<u8>, ProxyError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(ProxyError::AuthenticationFailed);
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|_| ProxyError::AuthenticationFailed)?;
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(ProxyError::AuthenticationFailed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn unique_key<'a>(jwks: &'a Jwks, kid: &str) -> Result<(&'a str, &'a str), ProxyError> {
    let mut matching = jwks.keys.iter().filter_map(|key| {
        if key.kid.as_deref() == Some(kid)
            && key.kty == "RSA"
            && key.alg.as_deref().is_none_or(|alg| alg == "RS256")
            && key.key_use.as_deref().is_none_or(|usage| usage == "sig")
        {
            Some((key.n.as_deref()?, key.e.as_deref()?))
        } else {
            None
        }
    });
    let key = matching.next().ok_or(ProxyError::AuthenticationFailed)?;
    if matching.next().is_some() {
        return Err(ProxyError::AuthenticationFailed);
    }
    Ok(key)
}

fn rsa_public_key(n: &[u8], e: &[u8]) -> Result<Vec<u8>, ProxyError> {
    // RFC 8017 RSAPublicKey DER sequence of modulus and exponent INTEGERs.
    fn integer(bytes: &[u8]) -> Result<Vec<u8>, ProxyError> {
        let first = bytes
            .iter()
            .position(|byte| *byte != 0)
            .ok_or(ProxyError::AuthenticationFailed)?;
        let value = &bytes[first..];
        let mut body = Vec::with_capacity(value.len() + 1);
        if value[0] & 0x80 != 0 {
            body.push(0);
        }
        body.extend_from_slice(value);
        let mut der = vec![0x02];
        der.extend(len_bytes(body.len()));
        der.extend(body);
        Ok(der)
    }
    fn len_bytes(size: usize) -> Vec<u8> {
        if size < 128 {
            return vec![size as u8];
        }
        let bytes = size.to_be_bytes();
        let start = bytes
            .iter()
            .position(|b| *b != 0)
            .unwrap_or(bytes.len() - 1);
        let length = &bytes[start..];
        let mut out = vec![0x80 | length.len() as u8];
        out.extend_from_slice(length);
        out
    }
    let mut body = integer(n)?;
    body.extend(integer(e)?);
    let mut der = vec![0x30];
    der.extend(len_bytes(body.len()));
    der.extend(body);
    Ok(der)
}

fn decode_json<T: for<'de> Deserialize<'de>>(part: &str) -> Result<T, ProxyError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| ProxyError::AuthenticationFailed)?;
    serde_json::from_slice(&bytes).map_err(|_| ProxyError::AuthenticationFailed)
}

fn same_auth_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("auth.openai.com")
        && url.port_or_known_default() == Some(443)
}

fn is_loopback(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_or_wrong_kid_and_non_rsa_keys() {
        let key = Jwk {
            kty: "RSA".into(),
            kid: Some("kid".into()),
            alg: Some("RS256".into()),
            key_use: Some("sig".into()),
            n: Some("AQ".into()),
            e: Some("Aw".into()),
        };
        assert!(
            unique_key(
                &Jwks {
                    keys: vec![key.clone(), key.clone()]
                },
                "kid"
            )
            .is_err()
        );
        assert!(unique_key(&Jwks { keys: vec![key] }, "other").is_err());
    }

    #[test]
    fn rejects_redirected_or_foreign_jwks_origins() {
        assert!(!same_auth_origin(
            &Url::parse("https://evil.invalid/jwks").unwrap()
        ));
        assert!(!same_auth_origin(
            &Url::parse("https://auth.openai.com:444/jwks").unwrap()
        ));
    }

    #[tokio::test]
    async fn verifies_synthetic_rs256_token_and_caches_jwks() {
        use axum::{Json, Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let jwks = include_str!("fixtures/siwc-test-jwks-2026-12-02.json");
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let app = Router::new().route(
            "/keys",
            get(move || {
                let body: serde_json::Value = serde_json::from_str(jwks).unwrap();
                request_count.fetch_add(1, Ordering::SeqCst);
                async move { Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let jwks_uri = Url::parse(&format!("{issuer}/keys")).unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let verifier = OidcVerifier::new(&issuer, jwks_uri, client).unwrap();
        let key = signing_key();
        let claims = serde_json::json!({
            "iss": issuer,
            "aud": "issued-client",
            "exp": SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() + 60,
            "nonce": "test-nonce",
            "sub": "synthetic-subject"
        });
        let token = signed_token(&key, "siwc-test-key", &claims);
        assert_eq!(
            verifier
                .verify(&token, "issued-client", "test-nonce")
                .await
                .unwrap()
                .sub,
            "synthetic-subject"
        );
        assert_eq!(
            verifier
                .verify(&token, "issued-client", "wrong-nonce")
                .await
                .unwrap_err()
                .code(),
            "authentication_failed"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        let mut single_array_aud = claims.clone();
        single_array_aud["aud"] = serde_json::json!(["issued-client"]);
        let single_array_token = signed_token(&key, "siwc-test-key", &single_array_aud);
        assert_eq!(
            verifier
                .verify(&single_array_token, "issued-client", "test-nonce")
                .await
                .unwrap()
                .sub,
            "synthetic-subject"
        );
        let mut multi_array_no_azp = claims.clone();
        multi_array_no_azp["aud"] = serde_json::json!(["issued-client", "other-client"]);
        let multi_array_token = signed_token(&key, "siwc-test-key", &multi_array_no_azp);
        assert!(
            verifier
                .verify(&multi_array_token, "issued-client", "test-nonce")
                .await
                .is_err()
        );

        for (field, invalid) in [
            ("iss", serde_json::json!("https://auth.example.invalid")),
            ("aud", serde_json::json!("another-client")),
            ("exp", serde_json::json!(10)),
            ("nonce", serde_json::json!("another-nonce")),
            ("sub", serde_json::json!("")),
        ] {
            let mut invalid_claims = claims.clone();
            invalid_claims[field] = invalid;
            let token = signed_token(&key, "siwc-test-key", &invalid_claims);
            assert!(
                verifier
                    .verify(&token, "issued-client", "test-nonce")
                    .await
                    .is_err(),
                "{field}"
            );
        }
        let (original, signature) = token.rsplit_once('.').unwrap();
        let mut broken = URL_SAFE_NO_PAD.decode(signature).unwrap();
        broken[0] ^= 1;
        let forged = format!("{original}.{}", URL_SAFE_NO_PAD.encode(broken));
        assert!(
            verifier
                .verify(&forged, "issued-client", "test-nonce")
                .await
                .is_err()
        );
        for alg in ["none", "HS256"] {
            let header = URL_SAFE_NO_PAD
                .encode(serde_json::json!({"alg":alg,"kid":"siwc-test-key"}).to_string());
            let token = format!(
                "{header}.{}.{signature}",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            );
            assert!(
                verifier
                    .verify(&token, "issued-client", "test-nonce")
                    .await
                    .is_err()
            );
        }
        let unknown = signed_token(&key, "rotated-key", &claims);
        let (a, b) = tokio::join!(
            verifier.verify(&unknown, "issued-client", "test-nonce"),
            verifier.verify(&unknown, "issued-client", "test-nonce")
        );
        assert!(a.is_err() && b.is_err());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        task.abort();
    }

    pub(in crate::providers::openai) fn signing_key() -> ring::signature::RsaKeyPair {
        // This fixture is a synthetic test-only key and must not be used outside tests.
        ring::signature::RsaKeyPair::from_pkcs8(include_bytes!(
            "fixtures/siwc-test-rsa-2026-12-02.der"
        ))
        .unwrap()
    }

    pub(in crate::providers::openai) fn signed_token(
        key: &ring::signature::RsaKeyPair,
        kid: &str,
        claims: &serde_json::Value,
    ) -> String {
        use ring::rand::SystemRandom;
        let header =
            URL_SAFE_NO_PAD.encode(serde_json::json!({"alg":"RS256", "kid":kid}).to_string());
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signing_input = format!("{header}.{claims}");
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(
            &signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )
        .unwrap();
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    #[test]
    fn der_integer_encoding_preserves_unsigned_values() {
        assert_eq!(
            integer_test(),
            vec![0x30, 0x07, 0x02, 0x02, 0x00, 0x80, 0x02, 0x01, 0x03]
        );
    }

    fn integer_test() -> Vec<u8> {
        rsa_public_key(&[0x80], &[3]).unwrap()
    }
}
