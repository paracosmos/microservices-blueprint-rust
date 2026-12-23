//! Publishing terms versions, by administrators.

use std::time::{Duration, SystemTime};

use blueprint_query::{Page, PageRequest};
use user_domain::{Locale, Role, Terms, TermsKind};

use crate::{AppError, TermsRepository, TermsService, UserRepository};

pub const MAX_TERMS_VERSION_CHARS: usize = 20;
pub const MAX_TERMS_TITLE_CHARS: usize = 200;
pub const MAX_TERMS_CONTENT_CHARS: usize = 50_000;
pub const MAX_TERMS_URL_CHARS: usize = 500;

/// A terms version as administrators see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedTerms {
    pub terms: Terms,
    /// Languages it is translated into.
    pub translations: Vec<Locale>,
    pub created_at: SystemTime,
}

/// What an administrator enters for a translation.
#[derive(Debug, Clone)]
pub struct TranslationDraft {
    pub locale: String,
    pub title: String,
    pub content: String,
}

/// A checked translation, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTranslation {
    pub locale: Locale,
    pub title: String,
    pub content: String,
}

impl NewTranslation {
    /// The original is in the default language, so that one is refused.
    pub fn check(draft: TranslationDraft) -> Result<Self, AppError> {
        let locale = Locale::parse(&draft.locale)?;
        if locale == Locale::default() {
            return Err(AppError::InvalidQuery(format!(
                "the original text is already in {}",
                locale.as_str()
            )));
        }
        Ok(Self {
            locale,
            title: text("title", draft.title.trim(), MAX_TERMS_TITLE_CHARS)?,
            content: text("content", draft.content.trim(), MAX_TERMS_CONTENT_CHARS)?,
        })
    }
}

/// A stored translation of a version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermsTranslation {
    pub terms_id: String,
    pub locale: Locale,
    pub title: String,
    pub content: String,
    pub created_at: SystemTime,
}

/// What an administrator enters for a new version.
#[derive(Debug, Clone)]
pub struct TermsDraft {
    pub kind: String,
    pub version: String,
    pub title: String,
    pub content: String,
    pub content_url: Option<String>,
    pub required: bool,
    /// `None` means now.
    pub effective_at: Option<SystemTime>,
}

/// A checked version, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTerms {
    pub kind: TermsKind,
    pub version: String,
    pub title: String,
    pub content: String,
    pub content_url: Option<String>,
    pub required: bool,
    pub effective_at: SystemTime,
}

impl NewTerms {
    /// Whole seconds count, so a version can take effect in the current one.
    pub fn check(draft: TermsDraft, now: SystemTime) -> Result<Self, AppError> {
        let effective_at = draft.effective_at.unwrap_or(now);
        if seconds(effective_at) < seconds(now) {
            return Err(AppError::InvalidQuery(
                "effectiveAt must not be in the past".into(),
            ));
        }
        if effective_at >= latest() {
            return Err(AppError::InvalidQuery(
                "effectiveAt must be before 2038".into(),
            ));
        }
        let content_url = draft.content_url.filter(|url| !url.is_empty());
        if content_url.as_deref().is_some_and(|url| !is_https(url)) {
            return Err(AppError::InvalidQuery(format!(
                "contentUrl must be an https address of at most {MAX_TERMS_URL_CHARS} characters"
            )));
        }
        Ok(Self {
            kind: TermsKind::parse(&draft.kind)?,
            version: text("version", draft.version.trim(), MAX_TERMS_VERSION_CHARS)?,
            title: text("title", draft.title.trim(), MAX_TERMS_TITLE_CHARS)?,
            content: text("content", draft.content.trim(), MAX_TERMS_CONTENT_CHARS)?,
            content_url,
            required: draft.required,
            effective_at,
        })
    }
}

/// The start of 2038: MySQL's `TIMESTAMP` ends later that month.
fn latest() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(2_145_916_800)
}

fn seconds(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn text(name: &str, value: &str, max: usize) -> Result<String, AppError> {
    if !(1..=max).contains(&value.chars().count()) {
        return Err(AppError::InvalidQuery(format!(
            "{name} must be 1 to {max} characters"
        )));
    }
    Ok(value.to_string())
}

/// The address becomes a link on a public page, so `javascript:` and the
/// like are refused.
fn is_https(raw: &str) -> bool {
    raw.chars().count() <= MAX_TERMS_URL_CHARS
        && url::Url::parse(raw).is_ok_and(|u| u.scheme() == "https" && u.host().is_some())
}

impl<T: TermsRepository, R: UserRepository> TermsService<T, R> {
    /// Every version, those not yet in effect included, by effective time,
    /// newest first.
    pub async fn published(
        &self,
        actor_id: &str,
        kind: Option<TermsKind>,
        page: &PageRequest,
    ) -> Result<Page<PublishedTerms>, AppError> {
        let actor = self.users.find_active_by_id(actor_id).await?;
        if !actor.is_some_and(|a| a.role == Some(Role::Admin) && !a.suspended) {
            return Err(AppError::Forbidden);
        }
        Ok(self.terms.page(kind, page).await?)
    }

    /// Publishes a version, which nobody can change afterwards.
    pub async fn publish(
        &self,
        actor_id: &str,
        draft: TermsDraft,
    ) -> Result<PublishedTerms, AppError> {
        let terms = NewTerms::check(draft, SystemTime::now())?;
        self.terms.publish(actor_id, terms).await
    }

    /// Adds a translation, which nobody can change afterwards.
    pub async fn translate(
        &self,
        actor_id: &str,
        terms_id: &str,
        draft: TranslationDraft,
    ) -> Result<TermsTranslation, AppError> {
        let translation = NewTranslation::check(draft)?;
        self.terms
            .add_translation(actor_id, terms_id, translation)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> TermsDraft {
        TermsDraft {
            kind: "TOS".into(),
            version: " 2 ".into(),
            title: "Terms".into(),
            content: "text".into(),
            content_url: None,
            required: true,
            effective_at: None,
        }
    }

    #[test]
    fn a_draft_is_checked() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(10_900);
        let checked = NewTerms::check(draft(), now).unwrap();
        assert_eq!((checked.version.as_str(), checked.effective_at), ("2", now));
        let same_second = TermsDraft {
            effective_at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
            content: "가".repeat(MAX_TERMS_CONTENT_CHARS),
            content_url: Some("https://example.com/terms".into()),
            ..draft()
        };
        assert!(NewTerms::check(same_second, now).is_ok());

        let url = |u: &str| TermsDraft {
            content_url: Some(u.into()),
            ..draft()
        };
        for (bad, message) in [
            (
                TermsDraft {
                    version: "v".repeat(21),
                    ..draft()
                },
                "version must be 1 to 20 characters",
            ),
            (
                TermsDraft {
                    title: " ".into(),
                    ..draft()
                },
                "title must be 1 to 200 characters",
            ),
            (
                TermsDraft {
                    content: "x".repeat(MAX_TERMS_CONTENT_CHARS + 1),
                    ..draft()
                },
                "content must be 1 to 50000 characters",
            ),
            (
                TermsDraft {
                    effective_at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(9)),
                    ..draft()
                },
                "effectiveAt must not be in the past",
            ),
            (
                url("http://example.com"),
                "contentUrl must be an https address of at most 500 characters",
            ),
            (
                url("javascript:alert(1)"),
                "contentUrl must be an https address of at most 500 characters",
            ),
        ] {
            assert_eq!(NewTerms::check(bad, now).unwrap_err().to_string(), message);
        }
    }

    #[test]
    fn a_translation_is_checked() {
        let draft = |locale: &str, title: &str, content: &str| TranslationDraft {
            locale: locale.into(),
            title: title.into(),
            content: content.into(),
        };
        let checked = NewTranslation::check(draft("en", " Terms ", "text")).unwrap();
        assert_eq!(
            (checked.locale, checked.title.as_str()),
            (Locale::En, "Terms")
        );
        let long = "x".repeat(MAX_TERMS_CONTENT_CHARS + 1);
        for (bad, message) in [
            (draft("ko", "t", "c"), "the original text is already in ko"),
            (draft("en", " ", "c"), "title must be 1 to 200 characters"),
            (
                draft("en", "t", &long),
                "content must be 1 to 50000 characters",
            ),
        ] {
            assert_eq!(NewTranslation::check(bad).unwrap_err().to_string(), message);
        }
        assert!(matches!(
            NewTranslation::check(draft("fr", "t", "c")),
            Err(AppError::Invalid(_))
        ));
    }
}
