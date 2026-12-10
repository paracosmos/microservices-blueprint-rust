//! Web push sender: RFC 8291 message encryption (aes128gcm, RFC 8188) and
//! RFC 8292 VAPID, sent with reqwest.
//!
//! Turned on with `push.enabled` (`APP__PUSH__ENABLED`); the key pair comes
//! from `VAPID_PUBLIC_KEY` and `VAPID_PRIVATE_KEY` (base64url, uncompressed
//! P-256 point and raw scalar), the names the Kotlin services read.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{self, ECDH_P256, PrivateKey, UnparsedPublicKey};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use user_application::{
    AUTH_LEN, Delivery, InfraError, P256DH_LEN, PushSender, PushSubscription, is_push_service,
};

const PUBLIC_KEY_ENV: &str = "VAPID_PUBLIC_KEY";
const PRIVATE_KEY_ENV: &str = "VAPID_PRIVATE_KEY";
/// Length of an uncompressed P-256 point.
const PUBLIC_KEY_LEN: usize = P256DH_LEN;
/// How long a push service keeps an undelivered message (RFC 8030 section 5.2).
const TTL_SECS: u32 = 86_400;
/// Lifetime of a VAPID token; RFC 8292 allows at most 24 hours.
const VAPID_LIFETIME: Duration = Duration::from_secs(12 * 3600);
/// Per message; the sends to one member run side by side.
const TIMEOUT: Duration = Duration::from_secs(5);
/// One record holds the whole message (RFC 8188 record size).
const RECORD_SIZE: u32 = 4096;
/// Body bytes before the record: salt, record size, key id length, key id.
const HEADER_LEN: usize = 16 + 4 + 1 + 65;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("{0} is not valid base64url")]
    Encoding(&'static str),
    #[error("{0} has the wrong length")]
    Length(&'static str),
    #[error("the key is not a valid P-256 key")]
    Key,
    #[error("the payload is too large for one record")]
    TooLarge,
}

pub(crate) fn decode(value: &str, name: &'static str, len: usize) -> Result<Vec<u8>, CryptoError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value.trim().trim_end_matches('='))
        .map_err(|_| CryptoError::Encoding(name))?;
    if bytes.len() == len {
        Ok(bytes)
    } else {
        Err(CryptoError::Length(name))
    }
}

struct Len(usize);

impl KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, CryptoError> {
    let prk = Salt::new(HKDF_SHA256, salt).extract(ikm);
    let info = [info];
    let okm = prk.expand(&info, Len(len)).map_err(|_| CryptoError::Key)?;
    let mut out = vec![0u8; len];
    okm.fill(&mut out).map_err(|_| CryptoError::Key)?;
    Ok(out)
}

/// Encrypts `payload` for one subscription (RFC 8291 section 3.4) with the
/// sender key `sender` and the record `salt`.
fn encrypt_with(
    payload: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
    sender: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, CryptoError> {
    // Push services need only accept 4096 body bytes (RFC 8291 section 4):
    // header, payload, the 0x02 delimiter and the 16-byte tag.
    if HEADER_LEN + payload.len() + 17 > RECORD_SIZE as usize {
        return Err(CryptoError::TooLarge);
    }
    let as_public = sender.compute_public_key().map_err(|_| CryptoError::Key)?;
    let as_public = as_public.as_ref();
    let ecdh_secret = agreement::agree(
        sender,
        UnparsedPublicKey::new(&ECDH_P256, ua_public),
        CryptoError::Key,
        |secret| Ok(secret.to_vec()),
    )?;
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf(auth_secret, &ecdh_secret, &key_info, 32)?;
    let cek = hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16)?;
    let nonce = hkdf(salt, &ikm, b"Content-Encoding: nonce\0", 12)?;

    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).map_err(|_| CryptoError::Key)?);
    let nonce = Nonce::try_assume_unique_for_key(&nonce).map_err(|_| CryptoError::Key)?;
    let mut record = payload.to_vec();
    record.push(0x02);
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut record)
        .map_err(|_| CryptoError::Key)?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.len() + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(u8::try_from(as_public.len()).map_err(|_| CryptoError::Key)?);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

/// Encrypts `payload` with a fresh sender key and salt.
pub fn encrypt(
    payload: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let sender = PrivateKey::generate(&ECDH_P256).map_err(|_| CryptoError::Key)?;
    let mut salt = [0u8; 16];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| CryptoError::Key)?;
    encrypt_with(payload, ua_public, auth_secret, &sender, &salt)
}

/// The application server's VAPID key pair (RFC 8292).
pub struct Vapid {
    key: EcdsaKeyPair,
    public_b64: String,
    subject: String,
}

impl Vapid {
    pub fn new(public_b64: &str, private_b64: &str, subject: &str) -> Result<Self, CryptoError> {
        let public = decode(public_b64, "VAPID_PUBLIC_KEY", PUBLIC_KEY_LEN)?;
        let private = decode(private_b64, "VAPID_PRIVATE_KEY", 32)?;
        let key = EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &private,
            &public,
        )
        .map_err(|_| CryptoError::Key)?;
        Ok(Self {
            public_b64: URL_SAFE_NO_PAD.encode(key.public_key().as_ref()),
            key,
            subject: subject.to_string(),
        })
    }

    /// `Authorization` header value for a push service origin, valid until
    /// `expires` (Unix seconds, at most 24 hours ahead).
    pub fn authorization(&self, audience: &str, expires: u64) -> Result<String, CryptoError> {
        let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({ "aud": audience, "exp": expires, "sub": self.subject });
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signing_input = format!("{header}.{claims}");
        let signature = self
            .key
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| CryptoError::Key)?;
        Ok(format!(
            "vapid t={signing_input}.{}, k={}",
            URL_SAFE_NO_PAD.encode(signature.as_ref()),
            self.public_b64
        ))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PushConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Contact for the push service (RFC 8292 section 2.1): a `mailto:` or
    /// `https:` URI.
    #[serde(default = "default_subject")]
    pub subject: String,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            subject: default_subject(),
        }
    }
}

fn default_subject() -> String {
    "mailto:admin@example.com".into()
}

#[derive(Debug, thiserror::Error)]
pub enum PushSetupError {
    #[error("web push is enabled but {0} is empty")]
    Missing(&'static str),
    #[error("push.subject must be a mailto: or https: URI")]
    Subject,
    #[error(transparent)]
    Key(#[from] CryptoError),
    #[error("HTTP client: {0}")]
    Client(String),
}

/// Sends web push messages, or only logs when push is off.
pub enum WebPushSender {
    Off,
    On(Box<Live>),
}

pub struct Live {
    http: reqwest::Client,
    vapid: Vapid,
}

impl WebPushSender {
    /// Builds the sender from `cfg` and the VAPID variables; an enabled
    /// sender without a valid key pair is an error, so a bad setting stops
    /// startup.
    pub fn from_env(cfg: &PushConfig) -> Result<Self, PushSetupError> {
        if !cfg.enabled {
            return Ok(Self::Off);
        }
        let var = |name: &'static str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or(PushSetupError::Missing(name))
        };
        let (public, private) = (var(PUBLIC_KEY_ENV)?, var(PRIVATE_KEY_ENV)?);
        Self::with_keys(cfg, &public, &private)
    }

    fn with_keys(cfg: &PushConfig, public: &str, private: &str) -> Result<Self, PushSetupError> {
        let subject = cfg.subject.trim();
        if !is_contact(subject) {
            return Err(PushSetupError::Subject);
        }
        let vapid = Vapid::new(public, private, subject)?;
        // No redirects: the allow-listed host is the only one ever contacted.
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PushSetupError::Client(e.to_string()))?;
        Ok(Self::On(Box::new(Live { http, vapid })))
    }
}

impl PushSender for WebPushSender {
    async fn send(&self, sub: &PushSubscription, payload: &[u8]) -> Result<Delivery, InfraError> {
        let Self::On(live) = self else {
            tracing::info!("web push is off (APP__PUSH__ENABLED); not sent");
            return Ok(Delivery::Skipped);
        };
        live.send(sub, payload).await
    }
}

impl Live {
    async fn send(&self, sub: &PushSubscription, payload: &[u8]) -> Result<Delivery, InfraError> {
        if !is_push_service(&sub.endpoint) {
            return Err(InfraError("endpoint is not an allowed push service".into()));
        }
        let url = url::Url::parse(&sub.endpoint).map_err(|e| InfraError(e.to_string()))?;
        let ua_public = decode(&sub.p256dh, "p256dh", P256DH_LEN).map_err(crypto)?;
        let auth = decode(&sub.auth, "auth", AUTH_LEN).map_err(crypto)?;
        let body = encrypt(payload, &ua_public, &auth).map_err(crypto)?;
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| InfraError(e.to_string()))?
            .saturating_add(VAPID_LIFETIME)
            .as_secs();
        let authorization = self
            .vapid
            .authorization(&url.origin().ascii_serialization(), expires)
            .map_err(crypto)?;
        let res = self
            .http
            .post(url)
            .header("TTL", TTL_SECS)
            .header("Urgency", "normal")
            .header(reqwest::header::CONTENT_ENCODING, "aes128gcm")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::AUTHORIZATION, authorization)
            .body(body)
            .send()
            .await
            // The URL is left out: the endpoint is a capability for the subscription.
            .map_err(|e| InfraError(e.without_url().to_string()))?;
        delivery(res.status())
    }
}

/// A `mailto:` address or an `https:` URL with a host (RFC 8292 section 2.1).
fn is_contact(subject: &str) -> bool {
    match subject.strip_prefix("mailto:") {
        Some(address) => address
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty()),
        None => {
            subject.starts_with("https://")
                && url::Url::parse(subject)
                    .is_ok_and(|u| u.host_str().is_some_and(|h| !h.is_empty()))
        }
    }
}

fn crypto(e: CryptoError) -> InfraError {
    InfraError(e.to_string())
}

/// 2xx is delivered; 404 and 410 mean the subscription is gone (RFC 8030
/// section 7.3, RFC 8292 section 4); anything else is a failure to retry
/// with a later message.
fn delivery(status: reqwest::StatusCode) -> Result<Delivery, InfraError> {
    match status.as_u16() {
        200..=299 => Ok(Delivery::Delivered),
        404 | 410 => Ok(Delivery::Gone),
        other => Err(InfraError(format!("push service answered {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::encoding::{AsBigEndian, EcPrivateKeyBin};
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey as VerifyKey};

    use super::*;

    fn b64(s: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(s).unwrap()
    }

    /// RFC 8291 Appendix A.
    #[test]
    fn encryption_matches_the_rfc_8291_example() {
        let sender = PrivateKey::from_private_key(
            &ECDH_P256,
            &b64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"),
        )
        .unwrap();
        let salt: [u8; 16] = b64("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = encrypt_with(
            b"When I grow up, I want to be a watermelon",
            &b64("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"),
            &b64("BTBZMqHH6r4Tts7J_aSIgg"),
            &sender,
            &salt,
        )
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_token_is_a_verifiable_es256_jwt() {
        let key = PrivateKey::generate(&ECDH_P256).unwrap();
        let private: EcPrivateKeyBin = key.as_be_bytes().unwrap();
        let public = key.compute_public_key().unwrap();
        let vapid = Vapid::new(
            &URL_SAFE_NO_PAD.encode(public.as_ref()),
            &URL_SAFE_NO_PAD.encode(private.as_ref()),
            "mailto:admin@example.com",
        )
        .unwrap();
        let header = vapid
            .authorization("https://push.example", 1_800_000_000)
            .unwrap();
        let (token, k) = header
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(b64(k), public.as_ref());
        let (input, sig) = token.rsplit_once('.').unwrap();
        VerifyKey::new(&ECDSA_P256_SHA256_FIXED, public.as_ref())
            .verify(input.as_bytes(), &b64(sig))
            .unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&b64(input.split_once('.').unwrap().1)).unwrap();
        assert_eq!(
            claims,
            serde_json::json!({"aud": "https://push.example", "exp": 1_800_000_000u64, "sub": "mailto:admin@example.com"})
        );
    }

    #[test]
    fn bad_keys_are_rejected() {
        assert!(matches!(
            decode("not base64!", "x", 65),
            Err(CryptoError::Encoding("x"))
        ));
        assert!(matches!(
            decode("AAAA", "x", 65),
            Err(CryptoError::Length("x"))
        ));
        assert!(encrypt(b"x", &[4u8; 65], &[0u8; 16]).is_err());
    }

    /// The browser side of RFC 8291: reads the header and decrypts.
    fn decrypt(body: &[u8], ua: &PrivateKey, auth: &[u8]) -> Vec<u8> {
        let (salt, rest) = body.split_at(16);
        assert_eq!(&rest[..4], &RECORD_SIZE.to_be_bytes());
        let id_len = usize::from(rest[4]);
        let (as_public, ct) = rest[5..].split_at(id_len);
        let ua_public = ua.compute_public_key().unwrap();
        let secret = agreement::agree(ua, UnparsedPublicKey::new(&ECDH_P256, as_public), (), |s| {
            Ok(s.to_vec())
        })
        .unwrap();
        let mut info = b"WebPush: info\0".to_vec();
        info.extend_from_slice(ua_public.as_ref());
        info.extend_from_slice(as_public);
        let ikm = hkdf(auth, &secret, &info, 32).unwrap();
        let cek = hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16).unwrap();
        let nonce = hkdf(salt, &ikm, b"Content-Encoding: nonce\0", 12).unwrap();
        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).unwrap());
        let mut record = ct.to_vec();
        let plain = key
            .open_in_place(
                Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                Aad::empty(),
                &mut record,
            )
            .unwrap();
        assert_eq!(plain.last(), Some(&0x02));
        plain[..plain.len() - 1].to_vec()
    }

    #[test]
    fn a_browser_key_pair_decrypts_what_encrypt_sends() {
        let ua = PrivateKey::generate(&ECDH_P256).unwrap();
        let ua_public = ua.compute_public_key().unwrap();
        let auth = [7u8; 16];
        let payload = br#"{"title":"t","body":"b"}"#;
        let one = encrypt(payload, ua_public.as_ref(), &auth).unwrap();
        let two = encrypt(payload, ua_public.as_ref(), &auth).unwrap();
        assert_ne!(one, two, "a fresh key and salt per message");
        assert_eq!(decrypt(&one, &ua, &auth), payload);
        assert!(matches!(
            encrypt(&[0; 3994], ua_public.as_ref(), &auth),
            Err(CryptoError::TooLarge)
        ));
        assert_eq!(
            encrypt(&[0; 3993], ua_public.as_ref(), &auth)
                .unwrap()
                .len(),
            4096
        );
    }

    #[test]
    fn push_service_answers_map_to_deliveries() {
        use reqwest::StatusCode;
        assert_eq!(delivery(StatusCode::CREATED).unwrap(), Delivery::Delivered);
        assert_eq!(delivery(StatusCode::NOT_FOUND).unwrap(), Delivery::Gone);
        assert_eq!(delivery(StatusCode::GONE).unwrap(), Delivery::Gone);
        for failed in [
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
        ] {
            assert!(delivery(failed).is_err(), "{failed}");
        }
    }

    fn keys() -> (String, String) {
        let key = PrivateKey::generate(&ECDH_P256).unwrap();
        let private: EcPrivateKeyBin = key.as_be_bytes().unwrap();
        (
            URL_SAFE_NO_PAD.encode(key.compute_public_key().unwrap().as_ref()),
            URL_SAFE_NO_PAD.encode(private.as_ref()),
        )
    }

    #[test]
    fn setup_checks_the_subject_and_the_key_pair() {
        let (public, private) = keys();
        let cfg = |subject: &str| PushConfig {
            enabled: true,
            subject: subject.into(),
        };
        assert!(
            WebPushSender::with_keys(&cfg("mailto:ops@example.com"), &public, &private).is_ok()
        );
        assert!(
            WebPushSender::with_keys(&cfg("https://example.com/contact"), &public, &private)
                .is_ok()
        );
        for bad in [
            "ops@example.com",
            "mailto:",
            "mailto:ops",
            "https:foo",
            "http://example.com",
        ] {
            assert!(
                matches!(
                    WebPushSender::with_keys(&cfg(bad), &public, &private),
                    Err(PushSetupError::Subject)
                ),
                "{bad}"
            );
        }
        let (other_public, _) = keys();
        assert!(matches!(
            WebPushSender::with_keys(&cfg("mailto:a@b.c"), &other_public, &private),
            Err(PushSetupError::Key(CryptoError::Key))
        ));
        assert!(matches!(
            WebPushSender::from_env(&PushConfig::default()),
            Ok(WebPushSender::Off)
        ));
    }

    #[tokio::test]
    async fn a_live_sender_refuses_endpoints_off_the_allow_list() {
        let (public, private) = keys();
        let sender = WebPushSender::with_keys(
            &PushConfig {
                enabled: true,
                subject: default_subject(),
            },
            &public,
            &private,
        )
        .unwrap();
        let sub = PushSubscription {
            endpoint: "https://127.0.0.1/push".into(),
            p256dh: public,
            auth: URL_SAFE_NO_PAD.encode([1u8; 16]),
        };
        let err = sender.send(&sub, b"x").await.unwrap_err();
        assert!(err.0.contains("not an allowed"), "{err}");
    }
}
