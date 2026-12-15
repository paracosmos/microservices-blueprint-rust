//! Second factor: time-based one-time passwords (TOTP, RFC 6238) that
//! authenticator apps such as Google Authenticator generate.
//!
//! - The shared secret is 20 random bytes (RFC 4226 section 4 asks for at
//!   least 128 bits and recommends 160), shown once as Base32 in an
//!   `otpauth://` URI for the app's QR scanner.
//! - Codes are 6 digits, HMAC-SHA-1, 30-second steps: the parameters every
//!   authenticator app supports. One step either side is accepted for clock
//!   drift (RFC 6238 section 5.2), each step once per member (replay), and
//!   codes are compared in constant time.
//! - The database keeps the secret sealed with AES-256-GCM (NIST SP
//!   800-38D): `base64(nonce(12) || ciphertext(20) || tag(16))`, 64
//!   characters, with the member id as additional data so a sealed secret
//!   cannot be moved to another row. The key comes from the environment
//!   (`APP__AUTH__MFA__ENCRYPTION_KEY`, 32 bytes in Base64).
//!
//! Off unless `auth.mfa.enabled`; enabled without a valid key stops the
//! process at startup ([`Mfa::from_config`]).

use std::sync::Arc;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::hmac;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use blueprint_core::secret::Secret;
use serde::Deserialize;

/// Bytes of a TOTP secret (160 bits, RFC 4226 section 4).
pub const SECRET_LEN: usize = 20;
/// Seconds per step (RFC 6238 default, the only period every app supports).
pub const STEP_SECS: u64 = 30;
/// Digits per code.
pub const DIGITS: u32 = 6;
/// Steps accepted before and after the current one.
const DRIFT_STEPS: u64 = 1;
/// How long a spent step is remembered: the whole accepted window.
pub const SPENT_STEP_SECS: u64 = STEP_SECS * (2 * DRIFT_STEPS + 1);
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;

/// The `auth.mfa` block.
#[derive(Debug, Clone, Deserialize)]
pub struct MfaConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 32 bytes in Base64. Secret: APP__AUTH__MFA__ENCRYPTION_KEY.
    #[serde(default)]
    pub encryption_key: Option<Secret<String>>,
    /// The name authenticator apps show next to the account.
    #[serde(default = "default_issuer")]
    pub issuer: String,
    /// Lifetime of the token between the first factor and the code.
    #[serde(default = "default_challenge_secs")]
    pub challenge_secs: u64,
    /// How long a new secret waits for its first code.
    #[serde(default = "default_enroll_secs")]
    pub enroll_secs: u64,
}

fn default_issuer() -> String {
    "Blueprint".into()
}

fn default_challenge_secs() -> u64 {
    300
}

fn default_enroll_secs() -> u64 {
    600
}

impl Default for MfaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            encryption_key: None,
            issuer: default_issuer(),
            challenge_secs: default_challenge_secs(),
            enroll_secs: default_enroll_secs(),
        }
    }
}

/// `auth.mfa` is enabled without a usable key.
#[derive(Debug, thiserror::Error)]
#[error("auth.mfa is enabled: {0}")]
pub struct MfaConfigError(&'static str);

/// TOTP when enabled; every check passes through when off.
#[derive(Clone, Default)]
pub struct Mfa(Option<Arc<Totp>>);

pub(crate) struct Totp {
    key: LessSafeKey,
    pub(crate) issuer: String,
    pub(crate) challenge_secs: u64,
    pub(crate) enroll_secs: u64,
}

impl Mfa {
    pub fn from_config(cfg: &MfaConfig) -> Result<Self, MfaConfigError> {
        if !cfg.enabled {
            return Ok(Self(None));
        }
        let raw = cfg
            .encryption_key
            .as_ref()
            .map(|k| k.expose().trim())
            .filter(|k| !k.is_empty())
            .ok_or(MfaConfigError("set APP__AUTH__MFA__ENCRYPTION_KEY"))?;
        let bytes = STANDARD
            .decode(raw)
            .map_err(|_| MfaConfigError("APP__AUTH__MFA__ENCRYPTION_KEY is not Base64"))?;
        if bytes.len() != KEY_LEN {
            return Err(MfaConfigError(
                "APP__AUTH__MFA__ENCRYPTION_KEY must be 32 bytes (openssl rand -base64 32)",
            ));
        }
        let key = UnboundKey::new(&AES_256_GCM, &bytes)
            .map_err(|_| MfaConfigError("APP__AUTH__MFA__ENCRYPTION_KEY was refused"))?;
        Ok(Self(Some(Arc::new(Totp {
            key: LessSafeKey::new(key),
            issuer: cfg.issuer.clone(),
            challenge_secs: cfg.challenge_secs,
            enroll_secs: cfg.enroll_secs,
        }))))
    }

    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn totp(&self) -> Option<&Totp> {
        self.0.as_deref()
    }
}

impl Totp {
    /// Seals `secret` for the row of `member_id`.
    pub(crate) fn seal(&self, member_id: &str, secret: &[u8]) -> Result<String, String> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let mut buf = secret.to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(member_id.as_bytes()),
                &mut buf,
            )
            .map_err(|_| "sealing failed".to_string())?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buf);
        Ok(STANDARD.encode(out))
    }

    /// The secret sealed for `member_id`; `None` when the value was not
    /// sealed with this key for this member.
    pub(crate) fn open(&self, member_id: &str, sealed: &str) -> Option<Vec<u8>> {
        let bytes = STANDARD.decode(sealed).ok()?;
        if bytes.len() < NONCE_LEN + TAG_LEN {
            return None;
        }
        let (nonce, rest) = bytes.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut buf = rest.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(member_id.as_bytes()), &mut buf)
            .ok()?;
        Some(plain.to_vec())
    }

    /// `otpauth://` URI for `account` (Key Uri Format of Google
    /// Authenticator; the parameters spelled out for other apps).
    pub(crate) fn uri(&self, account: &str, secret: &[u8]) -> String {
        let issuer = percent(&self.issuer);
        format!(
            "otpauth://totp/{issuer}:{}?secret={}&issuer={issuer}&algorithm=SHA1&digits={DIGITS}&period={STEP_SECS}",
            percent(account),
            base32(secret),
        )
    }
}

/// A new secret from the operating system's CSPRNG.
pub(crate) fn new_secret() -> Result<[u8; SECRET_LEN], getrandom::Error> {
    let mut secret = [0u8; SECRET_LEN];
    getrandom::fill(&mut secret)?;
    Ok(secret)
}

/// HOTP (RFC 4226 section 5.3): HMAC-SHA-1, dynamic truncation, `digits` digits.
pub fn hotp(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let mac = hmac::sign(&key, &counter.to_be_bytes());
    let mac = mac.as_ref();
    let offset = usize::from(mac[mac.len() - 1] & 0x0f);
    let bin = u32::from_be_bytes([
        mac[offset] & 0x7f,
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ]);
    bin % 10u32.pow(digits)
}

/// The step `code` belongs to, if it is right for `unix_secs` within the
/// drift window. Every candidate is computed and compared in constant time.
pub fn matching_step(secret: &[u8], code: &str, unix_secs: u64) -> Option<u64> {
    if code.len() != DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let now = unix_secs / STEP_SECS;
    let mut found = None;
    for step in now.saturating_sub(DRIFT_STEPS)..=now + DRIFT_STEPS {
        let want = format!(
            "{:0width$}",
            hotp(secret, step, DIGITS),
            width = DIGITS as usize
        );
        if verify_slices_are_equal(want.as_bytes(), code.as_bytes()).is_ok() {
            found = Some(step);
        }
    }
    found
}

/// RFC 4648 Base32 without padding, as authenticator apps expect.
pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u16 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u16::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[usize::from((buffer >> bits) & 0x1f)]));
        }
    }
    if bits > 0 {
        out.push(char::from(
            ALPHABET[usize::from((buffer << (5 - bits)) & 0x1f)],
        ));
    }
    out
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// RFC 6238 appendix B and RFC 4226 appendix D: the ASCII of "12345678901234567890".
    pub(crate) const RFC_SECRET: &[u8] = b"12345678901234567890";

    pub(crate) fn config() -> MfaConfig {
        MfaConfig {
            enabled: true,
            encryption_key: Some(Secret::new(STANDARD.encode([7u8; 32]))),
            ..MfaConfig::default()
        }
    }

    pub(crate) fn code_at(secret: &[u8], unix_secs: u64) -> String {
        format!("{:06}", hotp(secret, unix_secs / STEP_SECS, DIGITS))
    }

    #[test]
    fn hotp_matches_rfc_4226_appendix_d() {
        let want = [
            755224, 287082, 359152, 969429, 338314, 254676, 287922, 162583, 399871, 520489,
        ];
        for (counter, code) in want.into_iter().enumerate() {
            assert_eq!(
                hotp(RFC_SECRET, counter as u64, 6),
                code,
                "counter {counter}"
            );
        }
    }

    #[test]
    fn totp_matches_rfc_6238_appendix_b_sha1() {
        for (time, code) in [
            (59u64, 94287082u32),
            (1111111109, 7081804),
            (1111111111, 14050471),
            (1234567890, 89005924),
            (2000000000, 69279037),
            (20000000000, 65353130),
        ] {
            assert_eq!(hotp(RFC_SECRET, time / STEP_SECS, 8), code, "T = {time}");
        }
    }

    #[test]
    fn one_step_of_drift_is_accepted_and_no_more() {
        let now = 1_700_000_000;
        let step = now / STEP_SECS;
        assert_eq!(
            matching_step(RFC_SECRET, &code_at(RFC_SECRET, now), now),
            Some(step)
        );
        assert_eq!(
            matching_step(RFC_SECRET, &code_at(RFC_SECRET, now - 30), now),
            Some(step - 1)
        );
        assert_eq!(
            matching_step(RFC_SECRET, &code_at(RFC_SECRET, now + 30), now),
            Some(step + 1)
        );
        assert_eq!(
            matching_step(RFC_SECRET, &code_at(RFC_SECRET, now - 60), now),
            None
        );
        assert_eq!(
            matching_step(RFC_SECRET, &code_at(RFC_SECRET, now + 60), now),
            None
        );
    }

    #[test]
    fn malformed_codes_never_match() {
        let now = 1_700_000_000;
        let code = code_at(RFC_SECRET, now);
        for bad in ["", "12345", "1234567", "12345a", " 12345", "１２３４５６"] {
            assert_eq!(matching_step(RFC_SECRET, bad, now), None, "{bad:?}");
        }
        assert_eq!(matching_step(RFC_SECRET, &format!("{code} "), now), None);
    }

    #[test]
    fn base32_follows_rfc_4648() {
        // RFC 4648 section 10, without padding.
        for (input, want) in [
            ("", ""),
            ("f", "MY"),
            ("fo", "MZXQ"),
            ("foo", "MZXW6"),
            ("foob", "MZXW6YQ"),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI"),
        ] {
            assert_eq!(base32(input.as_bytes()), want);
        }
        assert_eq!(base32(RFC_SECRET), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    }

    #[test]
    fn a_sealed_secret_opens_only_for_its_member_and_key() {
        let mfa = Mfa::from_config(&config()).unwrap();
        let totp = mfa.totp().unwrap();
        let secret = new_secret().unwrap();
        let sealed = totp.seal("m-1", &secret).unwrap();
        assert_eq!(sealed.len(), 64, "fits VARCHAR(128) with room");
        assert_ne!(totp.seal("m-1", &secret).unwrap(), sealed, "fresh nonce");
        assert_eq!(totp.open("m-1", &sealed).unwrap(), secret);
        assert_eq!(totp.open("m-2", &sealed), None, "bound to the row");

        let mut other = config();
        other.encryption_key = Some(Secret::new(STANDARD.encode([8u8; 32])));
        let other = Mfa::from_config(&other).unwrap();
        assert_eq!(other.totp().unwrap().open("m-1", &sealed), None);
        assert_eq!(totp.open("m-1", "not base64!"), None);
        assert_eq!(totp.open("m-1", "AAAA"), None);
    }

    #[test]
    fn a_value_sealed_by_the_kotlin_services_opens_here() {
        // The same vector is in the Kotlin AesGcmSecretSealerTest: key [7; 32], member "m-1".
        let sealed = "AAECAwQFBgcICQoLKbPaRCg/7nFOgtSu0WxZzNYEj74mAdB0BRcyykJEH5TeZQBh";
        let mfa = Mfa::from_config(&config()).unwrap();
        assert_eq!(mfa.totp().unwrap().open("m-1", sealed).unwrap(), RFC_SECRET);
    }

    #[test]
    fn enabled_needs_a_32_byte_base64_key() {
        assert!(!Mfa::from_config(&MfaConfig::default()).unwrap().enabled());
        assert!(Mfa::from_config(&config()).unwrap().enabled());
        for key in [None, Some(""), Some("  "), Some("%%%"), Some("AAAA")] {
            let cfg = MfaConfig {
                encryption_key: key.map(|k| Secret::new(k.to_string())),
                ..config()
            };
            let err = Mfa::from_config(&cfg).err().unwrap().to_string();
            assert!(err.contains("APP__AUTH__MFA__ENCRYPTION_KEY"), "{err}");
        }
    }

    #[test]
    fn the_uri_names_the_issuer_and_account_and_carries_the_secret() {
        let mfa = Mfa::from_config(&config()).unwrap();
        let uri = mfa.totp().unwrap().uri("kim lee+1@example.com", RFC_SECRET);
        assert_eq!(
            uri,
            "otpauth://totp/Blueprint:kim%20lee%2B1%40example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Blueprint&algorithm=SHA1&digits=6&period=30"
        );
    }
}
