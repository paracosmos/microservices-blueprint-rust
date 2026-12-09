//! Access tokens: RS256 JWT, and the JWKS that publishes the public key.
//!
//! The private key stays in the process that hosts auth. The edge proxy (Envoy) fetches the JWKS,
//! verifies `iss`, `aud`, `exp` and the signature, then passes the subject
//! to the services as `x-user-id`. The algorithm is fixed to RS256.

use crate::port::{IssuedToken, TokenError, TokenIssuer};
use blueprint_core::secret::Secret;
use jsonwebtoken::jwk::{Jwk, JwkSet, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// The `auth` block of the host's configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    pub jwt: JwtConfig,
    /// Google and Apple sign-in. All off when the block is absent.
    #[serde(default)]
    pub oauth: crate::oauth::OAuthConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JwtConfig {
    pub issuer: String,
    pub audience: String,
    /// Short on purpose: a withdrawn member's token stays valid until it
    /// expires (board also asks user over gRPC before writing).
    pub access_ttl_secs: u64,
    /// Key id written in the token header and the JWKS, for key rotation.
    pub key_id: String,
    /// PKCS#8 PEM. Secret: APP__AUTH__JWT__PRIVATE_KEY_PEM.
    pub private_key_pem: Secret<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub iss: String,
    pub aud: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

pub struct JwtIssuer {
    key: EncodingKey,
    header: Header,
    issuer: String,
    audience: String,
    ttl: u64,
    jwks: JwkSet,
}

impl JwtIssuer {
    pub fn new(cfg: &JwtConfig) -> Result<Self, jsonwebtoken::errors::Error> {
        // PEM in an environment variable often arrives with literal "\n".
        let pem = cfg.private_key_pem.expose().replace("\\n", "\n");
        let key = EncodingKey::from_rsa_pem(pem.as_bytes())?;
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(cfg.key_id.clone());

        let mut jwk = Jwk::from_encoding_key(&key, Algorithm::RS256)?;
        jwk.common.key_id = Some(cfg.key_id.clone());
        jwk.common.public_key_use = Some(PublicKeyUse::Signature);
        jwk.common.key_algorithm = Some(KeyAlgorithm::RS256);

        Ok(Self {
            key,
            header,
            issuer: cfg.issuer.clone(),
            audience: cfg.audience.clone(),
            ttl: cfg.access_ttl_secs,
            jwks: JwkSet { keys: vec![jwk] },
        })
    }

    /// Public keys only (RFC 7517). Safe to serve to anyone.
    pub fn jwks(&self) -> &JwkSet {
        &self.jwks
    }
}

impl TokenIssuer for JwtIssuer {
    fn issue(&self, user_id: &str) -> Result<IssuedToken, TokenError> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let claims = Claims {
            sub: user_id.to_string(),
            iss: self.issuer.clone(),
            aud: self.audience.clone(),
            iat: now,
            exp: now + self.ttl as i64,
            jti: uuid::Uuid::now_v7().to_string(),
        };
        let token =
            encode(&self.header, &claims, &self.key).map_err(|e| TokenError(e.to_string()))?;
        Ok(IssuedToken {
            token,
            expires_in: self.ttl,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use jsonwebtoken::{DecodingKey, Validation, decode};

    use super::*;

    // Test-only key pair, generated for this repository. Never use it anywhere else.
    pub const TEST_PRIVATE_PEM: &str = include_str!("../testdata/jwt-test-private.pem");
    pub const TEST_PUBLIC_PEM: &str = include_str!("../testdata/jwt-test-public.pem");

    pub fn config() -> JwtConfig {
        JwtConfig {
            issuer: "blueprint-auth".into(),
            audience: "blueprint".into(),
            access_ttl_secs: 900,
            key_id: "test".into(),
            private_key_pem: Secret::new(TEST_PRIVATE_PEM.into()),
        }
    }

    pub fn verify(token: &str, key: &DecodingKey) -> String {
        let mut v = Validation::new(Algorithm::RS256);
        v.set_issuer(&["blueprint-auth"]);
        v.set_audience(&["blueprint"]);
        decode::<Claims>(token, key, &v).unwrap().claims.sub
    }

    #[test]
    fn issued_tokens_verify_with_the_public_key_and_the_jwks() {
        let issuer = JwtIssuer::new(&config()).unwrap();
        let token = issuer.issue("u-1").unwrap().token;

        let pem = DecodingKey::from_rsa_pem(TEST_PUBLIC_PEM.as_bytes()).unwrap();
        assert_eq!(verify(&token, &pem), "u-1");

        let jwk = issuer.jwks().find("test").expect("kid in JWKS");
        assert_eq!(verify(&token, &DecodingKey::from_jwk(jwk).unwrap()), "u-1");
    }

    #[test]
    fn jwks_holds_no_private_parts() {
        let issuer = JwtIssuer::new(&config()).unwrap();
        let json = serde_json::to_value(issuer.jwks()).unwrap();
        let key = &json["keys"][0];
        assert_eq!(key["kty"], "RSA");
        assert_eq!(key["alg"], "RS256");
        assert_eq!(key["use"], "sig");
        for private in ["d", "p", "q", "dp", "dq", "qi"] {
            assert!(
                key.get(private).is_none(),
                "{private} must not be published"
            );
        }
    }

    #[test]
    fn escaped_newlines_in_pem_are_accepted() {
        let mut cfg = config();
        cfg.private_key_pem = Secret::new(TEST_PRIVATE_PEM.replace('\n', "\\n"));
        assert!(JwtIssuer::new(&cfg).is_ok());
    }
}
