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
//!   (`APP__AUTH__MFA__ENCRYPTION_KEY`, 32 bytes in Base64) with its version
//!   (`APP__AUTH__MFA__KEY_VERSION`), stored next to each sealed secret.
//!   Retired keys stay readable through `APP__AUTH__MFA__PREVIOUS_KEYS` until
//!   `reencrypt-totp` has sealed every secret again with the current key.
//! - Recovery codes: 120 random bits each, shown once, stored as SHA-256.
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
const KEY_LEN: usize = 32;
/// Recovery codes issued at a time.
pub const RECOVERY_CODES: usize = 10;
/// Letters per recovery code: 24 of 32 symbols carry 120 bits, above the
/// 112 bits that let a plain hash store them (NIST SP 800-63B look-up secrets).
const RECOVERY_CODE_LEN: usize = 24;
/// Crockford Base32: no I, L, O or U, so codes are easy to read aloud.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const TAG_LEN: usize = 16;

/// The `auth.mfa` block.
#[derive(Debug, Clone, Deserialize)]
pub struct MfaConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The current key: 32 bytes in Base64. Secret: APP__AUTH__MFA__ENCRYPTION_KEY.
    #[serde(default)]
    pub encryption_key: Option<Secret<String>>,
    /// Version of the current key, 1 to 32767, stored with every secret it seals.
    #[serde(default = "default_key_version")]
    pub key_version: i16,
    /// Retired keys that still open older secrets: `<version>:<base64>`,
    /// comma-separated. Secret: APP__AUTH__MFA__PREVIOUS_KEYS.
    #[serde(default)]
    pub previous_keys: Option<Secret<String>>,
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

fn default_key_version() -> i16 {
    1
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
            key_version: default_key_version(),
            previous_keys: None,
            issuer: default_issuer(),
            challenge_secs: default_challenge_secs(),
            enroll_secs: default_enroll_secs(),
        }
    }
}

/// `auth.mfa` is enabled without usable keys.
#[derive(Debug, thiserror::Error)]
#[error("auth.mfa is enabled: {0}")]
pub struct MfaConfigError(&'static str);

/// A member's TOTP as the member store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTotp {
    /// `base64(nonce || ciphertext || tag)`.
    pub sealed: String,
    /// The version of the key that sealed it.
    pub key_version: i16,
}

/// TOTP when enabled; every check passes through when off.
#[derive(Clone, Default)]
pub struct Mfa(Option<Arc<Totp>>);

pub(crate) struct Totp {
    /// The current key first, then the retired ones.
    keys: Vec<(i16, LessSafeKey)>,
    pub(crate) issuer: String,
    pub(crate) challenge_secs: u64,
    pub(crate) enroll_secs: u64,
}

fn aead_key(
    raw: &str,
    not_base64: &'static str,
    wrong_length: &'static str,
) -> Result<LessSafeKey, MfaConfigError> {
    let bytes = STANDARD
        .decode(raw.trim())
        .map_err(|_| MfaConfigError(not_base64))?;
    if bytes.len() != KEY_LEN {
        return Err(MfaConfigError(wrong_length));
    }
    let key = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| MfaConfigError(wrong_length))?;
    Ok(LessSafeKey::new(key))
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
        if cfg.key_version < 1 {
            return Err(MfaConfigError(
                "APP__AUTH__MFA__KEY_VERSION must be 1 to 32767",
            ));
        }
        let mut keys = vec![(
            cfg.key_version,
            aead_key(
                raw,
                "APP__AUTH__MFA__ENCRYPTION_KEY is not Base64",
                "APP__AUTH__MFA__ENCRYPTION_KEY must be 32 bytes (openssl rand -base64 32)",
            )?,
        )];
        let previous = cfg.previous_keys.as_ref().map_or("", |k| k.expose().trim());
        for entry in previous.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (version, key) = entry.split_once(':').ok_or(MfaConfigError(
                "APP__AUTH__MFA__PREVIOUS_KEYS entries are <version>:<base64 key>",
            ))?;
            let version = version
                .trim()
                .parse::<i16>()
                .ok()
                .filter(|v| *v >= 1)
                .ok_or(MfaConfigError(
                    "APP__AUTH__MFA__PREVIOUS_KEYS versions must be 1 to 32767",
                ))?;
            if keys.iter().any(|(v, _)| *v == version) {
                return Err(MfaConfigError(
                    "APP__AUTH__MFA__PREVIOUS_KEYS repeats a version or the current APP__AUTH__MFA__KEY_VERSION",
                ));
            }
            keys.push((
                version,
                aead_key(
                    key,
                    "APP__AUTH__MFA__PREVIOUS_KEYS holds a key that is not Base64",
                    "APP__AUTH__MFA__PREVIOUS_KEYS keys must be 32 bytes",
                )?,
            ));
        }
        Ok(Self(Some(Arc::new(Totp {
            keys,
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

    /// The version of the current key; `None` while MFA is off.
    pub fn key_version(&self) -> Option<i16> {
        self.0.as_deref().map(Totp::current_version)
    }

    /// The member's secret sealed again with the current key, for
    /// `reencrypt-totp`. Errors when MFA is off or no configured key opens it.
    pub fn reseal(&self, member_id: &str, stored: &StoredTotp) -> Result<StoredTotp, String> {
        let totp = self.totp().ok_or("auth.mfa is off")?;
        let secret = totp.open(member_id, stored).ok_or_else(|| {
            format!(
                "no configured key of version {} opens the secret",
                stored.key_version
            )
        })?;
        totp.seal(member_id, &secret)
    }
}

impl Totp {
    pub(crate) fn current_version(&self) -> i16 {
        self.keys[0].0
    }

    /// Seals `secret` for the row of `member_id` with the current key.
    pub(crate) fn seal(&self, member_id: &str, secret: &[u8]) -> Result<StoredTotp, String> {
        let (version, key) = &self.keys[0];
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let mut buf = secret.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(member_id.as_bytes()),
            &mut buf,
        )
        .map_err(|_| "sealing failed".to_string())?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buf);
        Ok(StoredTotp {
            sealed: STANDARD.encode(out),
            key_version: *version,
        })
    }

    /// The secret sealed for `member_id`; `None` when no configured key of
    /// its version opens it for this member.
    pub(crate) fn open(&self, member_id: &str, stored: &StoredTotp) -> Option<Vec<u8>> {
        let (_, key) = self.keys.iter().find(|(v, _)| *v == stored.key_version)?;
        let bytes = STANDARD.decode(&stored.sealed).ok()?;
        if bytes.len() < NONCE_LEN + TAG_LEN {
            return None;
        }
        let (nonce, rest) = bytes.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut buf = rest.to_vec();
        let plain = key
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

/// New recovery codes, grouped `XXXX-XXXX-...` for reading, and their hashes.
pub(crate) fn new_recovery_codes() -> Result<(Vec<String>, Vec<String>), getrandom::Error> {
    let mut codes = Vec::with_capacity(RECOVERY_CODES);
    let mut hashes = Vec::with_capacity(RECOVERY_CODES);
    for _ in 0..RECOVERY_CODES {
        let mut bytes = [0u8; RECOVERY_CODE_LEN];
        getrandom::fill(&mut bytes)?;
        // 32 divides 256, so each byte picks a symbol without bias.
        let plain: String = bytes
            .iter()
            .map(|b| char::from(CROCKFORD[usize::from(b % 32)]))
            .collect();
        hashes.push(recovery_code_hash(&plain).unwrap_or_default());
        let grouped: Vec<&str> = (0..RECOVERY_CODE_LEN)
            .step_by(4)
            .map(|i| &plain[i..i + 4])
            .collect();
        codes.push(grouped.join("-"));
    }
    Ok((codes, hashes))
}

/// Hex SHA-256 of a recovery code as typed: case, spaces and hyphens do not
/// matter, and O, I and L read as 0, 1 and 1 (Crockford). `None` if it is
/// not shaped like a recovery code.
pub(crate) fn recovery_code_hash(typed: &str) -> Option<String> {
    let mut plain = String::with_capacity(RECOVERY_CODE_LEN);
    for c in typed.chars().filter(|c| !matches!(c, '-' | ' ')) {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !c.is_ascii() || !CROCKFORD.contains(&(c as u8)) {
            return None;
        }
        plain.push(c);
    }
    if plain.len() != RECOVERY_CODE_LEN {
        return None;
    }
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, plain.as_bytes());
    Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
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
        let stored = totp.seal("m-1", &secret).unwrap();
        assert_eq!(stored.sealed.len(), 64, "fits VARCHAR(128) with room");
        assert_eq!(stored.key_version, 1);
        assert_ne!(totp.seal("m-1", &secret).unwrap(), stored, "fresh nonce");
        assert_eq!(totp.open("m-1", &stored).unwrap(), secret);
        assert_eq!(totp.open("m-2", &stored), None, "bound to the row");

        let mut other = config();
        other.encryption_key = Some(Secret::new(STANDARD.encode([8u8; 32])));
        let other = Mfa::from_config(&other).unwrap();
        assert_eq!(other.totp().unwrap().open("m-1", &stored), None);
        let unknown_version = StoredTotp {
            key_version: 2,
            ..stored.clone()
        };
        assert_eq!(totp.open("m-1", &unknown_version), None);
        for bad in ["not base64!", "AAAA"] {
            let bad = StoredTotp {
                sealed: bad.into(),
                key_version: 1,
            };
            assert_eq!(totp.open("m-1", &bad), None);
        }
    }

    #[test]
    fn a_value_sealed_by_the_kotlin_services_opens_here() {
        // The same vector is in the Kotlin AesGcmSecretSealerTest: key [7; 32], member "m-1".
        let stored = StoredTotp {
            sealed: "AAECAwQFBgcICQoLKbPaRCg/7nFOgtSu0WxZzNYEj74mAdB0BRcyykJEH5TeZQBh".into(),
            key_version: 1,
        };
        let mfa = Mfa::from_config(&config()).unwrap();
        assert_eq!(
            mfa.totp().unwrap().open("m-1", &stored).unwrap(),
            RFC_SECRET
        );
    }

    #[test]
    fn a_rotated_key_still_opens_old_secrets_and_reseals_them() {
        let old = Mfa::from_config(&config()).unwrap();
        let stored = old.totp().unwrap().seal("m-1", RFC_SECRET).unwrap();

        let rotated = MfaConfig {
            encryption_key: Some(Secret::new(STANDARD.encode([9u8; 32]))),
            key_version: 2,
            previous_keys: Some(Secret::new(format!("1:{}", STANDARD.encode([7u8; 32])))),
            ..config()
        };
        let mfa = Mfa::from_config(&rotated).unwrap();
        assert_eq!(mfa.key_version(), Some(2));
        let totp = mfa.totp().unwrap();
        assert_eq!(totp.open("m-1", &stored).unwrap(), RFC_SECRET);
        assert_eq!(totp.seal("m-1", RFC_SECRET).unwrap().key_version, 2);

        let resealed = mfa.reseal("m-1", &stored).unwrap();
        assert_eq!(resealed.key_version, 2);
        assert_eq!(totp.open("m-1", &resealed).unwrap(), RFC_SECRET);

        // Once the old key is removed, only the resealed value opens.
        let retired = MfaConfig {
            previous_keys: None,
            ..rotated
        };
        let mfa = Mfa::from_config(&retired).unwrap();
        assert_eq!(mfa.totp().unwrap().open("m-1", &stored), None);
        assert!(mfa.reseal("m-1", &stored).is_err());
        assert_eq!(
            mfa.totp().unwrap().open("m-1", &resealed).unwrap(),
            RFC_SECRET
        );
        assert!(Mfa::default().reseal("m-1", &resealed).is_err());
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
    fn versions_and_previous_keys_are_checked() {
        let key = STANDARD.encode([1u8; 32]);
        for (version, previous, names) in [
            (0, String::new(), "APP__AUTH__MFA__KEY_VERSION"),
            (-1, String::new(), "APP__AUTH__MFA__KEY_VERSION"),
            (2, "nothing".to_string(), "APP__AUTH__MFA__PREVIOUS_KEYS"),
            (2, format!("x:{key}"), "APP__AUTH__MFA__PREVIOUS_KEYS"),
            (2, format!("0:{key}"), "APP__AUTH__MFA__PREVIOUS_KEYS"),
            (2, format!("2:{key}"), "APP__AUTH__MFA__PREVIOUS_KEYS"),
            (
                3,
                format!("1:{key},1:{key}"),
                "APP__AUTH__MFA__PREVIOUS_KEYS",
            ),
            (2, "1:AAAA".to_string(), "APP__AUTH__MFA__PREVIOUS_KEYS"),
            (2, "1:%%%".to_string(), "APP__AUTH__MFA__PREVIOUS_KEYS"),
        ] {
            let cfg = MfaConfig {
                key_version: version,
                previous_keys: Some(Secret::new(previous.clone())),
                ..config()
            };
            let err = Mfa::from_config(&cfg).err().unwrap().to_string();
            assert!(err.contains(names), "{version} {previous}: {err}");
        }
        let cfg = MfaConfig {
            key_version: 3,
            previous_keys: Some(Secret::new(format!(" 1:{key} , 2:{key} ,"))),
            ..config()
        };
        assert_eq!(Mfa::from_config(&cfg).unwrap().key_version(), Some(3));
    }

    #[test]
    fn recovery_codes_are_shown_grouped_and_stored_as_hashes() {
        let (codes, hashes) = new_recovery_codes().unwrap();
        assert_eq!(codes.len(), RECOVERY_CODES);
        assert_eq!(hashes.len(), RECOVERY_CODES);
        for (code, hash) in codes.iter().zip(&hashes) {
            assert_eq!(code.len(), 29, "{code}");
            assert_eq!(code.matches('-').count(), 5, "{code}");
            assert_eq!(hash.len(), 64);
            assert_eq!(recovery_code_hash(code).as_ref(), Some(hash));
            let loose = code.replace('-', " ").to_lowercase();
            assert_eq!(recovery_code_hash(&loose).as_ref(), Some(hash));
        }
        let unique: std::collections::HashSet<_> = hashes.iter().collect();
        assert_eq!(unique.len(), RECOVERY_CODES);
    }

    #[test]
    fn recovery_code_hashes_read_crockford_and_refuse_other_shapes() {
        let typed = "0000-1111-2222-3333-4444-5555";
        assert_eq!(
            recovery_code_hash("oooo-iiii-2222-3333-4444-5555"),
            recovery_code_hash(typed)
        );
        assert_eq!(
            recovery_code_hash("OOOO-LLLL-2222-3333-4444-5555"),
            recovery_code_hash(typed)
        );
        // SHA-256 of the 24 symbols without separators; the Kotlin tests use the same vector.
        assert_eq!(
            recovery_code_hash(typed).unwrap(),
            "5a98f918a502463c646abf98530872f8b7c51434aeca871510f8c536014c4e73"
        );
        for bad in [
            "",
            "123456",
            "0000-1111-2222-3333-4444-555",
            "0000-1111-2222-3333-4444-5555-6",
            "UUUU-1111-2222-3333-4444-5555",
            "ÄÄÄÄ-1111-2222-3333-4444-5555",
        ] {
            assert_eq!(recovery_code_hash(bad), None, "{bad:?}");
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
