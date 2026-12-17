//! Inputs of list queries, checked once when they are built, and the page
//! they answer with. `application` crates use these types, so this crate
//! knows nothing about HTTP or the database; `blueprint_core::query` reads
//! them from a request.

pub mod audit;

use time::macros::format_description;
use time::{Date, Duration};

/// Largest page size, and the deepest page: offsets stay bounded so a
/// request cannot make the database skip millions of rows.
pub const MAX_PAGE_SIZE: u64 = 100;
pub const MAX_PAGE: u64 = 1_000;
pub const DEFAULT_PAGE_SIZE: u64 = 20;

/// Longest search text, in characters.
pub const MAX_SEARCH_CHARS: usize = 100;

/// Why an input was refused; the text is shown to the client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct QueryError(String);

/// Which page of a list, counted from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest {
    page: u64,
    size: u64,
}

impl PageRequest {
    /// `size` 0 means [`DEFAULT_PAGE_SIZE`].
    pub fn new(page: u64, size: u64) -> Result<Self, QueryError> {
        if page > MAX_PAGE {
            return Err(QueryError(format!("page must be between 0 and {MAX_PAGE}")));
        }
        if size > MAX_PAGE_SIZE {
            return Err(QueryError(format!(
                "size must be between 0 and {MAX_PAGE_SIZE}"
            )));
        }
        let size = if size == 0 { DEFAULT_PAGE_SIZE } else { size };
        Ok(Self { page, size })
    }

    pub fn page(&self) -> u64 {
        self.page
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Items before this page.
    pub fn offset(&self) -> u64 {
        self.page * self.size
    }

    /// Most items on this page.
    pub fn limit(&self) -> u64 {
        self.size
    }
}

impl Default for PageRequest {
    fn default() -> Self {
        Self {
            page: 0,
            size: DEFAULT_PAGE_SIZE,
        }
    }
}

/// One page of a list, and how many items the whole list has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: u64,
    pub size: u64,
    pub total_elements: u64,
}

impl<T> Page<T> {
    pub fn new(items: Vec<T>, request: &PageRequest, total_elements: u64) -> Self {
        Self {
            items,
            page: request.page,
            size: request.size,
            total_elements,
        }
    }

    pub fn map<U>(self, f: impl FnMut(T) -> U) -> Page<U> {
        Page {
            items: self.items.into_iter().map(f).collect(),
            page: self.page,
            size: self.size,
            total_elements: self.total_elements,
        }
    }
}

/// Whole days in UTC, from the first day's start to the last day's end; a
/// side that is `None` is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Period {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

impl Period {
    /// `from` and `to` are dates, `YYYY-MM-DD`, both included; an empty one
    /// counts as absent.
    pub fn parse(from: Option<&str>, to: Option<&str>) -> Result<Self, QueryError> {
        let start_ms = day(from)?.map(midnight_ms);
        let end_ms = match day(to)? {
            Some(last) => Some(midnight_ms(
                last.checked_add(Duration::DAY).ok_or_else(bad_date)?,
            )),
            None => None,
        };
        if let (Some(start), Some(end)) = (start_ms, end_ms)
            && start >= end
        {
            return Err(QueryError("from must not be after to".into()));
        }
        Ok(Self { start_ms, end_ms })
    }

    /// First instant, in Unix milliseconds, included.
    pub fn start_ms(&self) -> Option<i64> {
        self.start_ms
    }

    /// Last instant, in Unix milliseconds, excluded.
    pub fn end_ms(&self) -> Option<i64> {
        self.end_ms
    }
}

fn bad_date() -> QueryError {
    QueryError("dates use YYYY-MM-DD".into())
}

fn day(raw: Option<&str>) -> Result<Option<Date>, QueryError> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    // The parser also takes a signed year.
    if raw.len() != 10 || !raw.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(bad_date());
    }
    Date::parse(raw, format_description!("[year]-[month]-[day]"))
        .map(Some)
        .map_err(|_| bad_date())
}

fn midnight_ms(day: Date) -> i64 {
    day.midnight().assume_utc().unix_timestamp() * 1_000
}

/// Text to search for: trimmed, 1 to [`MAX_SEARCH_CHARS`] characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchText(String);

impl SearchText {
    pub fn parse(raw: &str) -> Result<Self, QueryError> {
        let text = raw.trim();
        if !(1..=MAX_SEARCH_CHARS).contains(&text.chars().count()) {
            return Err(QueryError(format!(
                "q must be 1 to {MAX_SEARCH_CHARS} characters"
            )));
        }
        Ok(Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The choice a filter parameter names, or `None` when absent or empty.
pub fn one_of<T: Copy>(
    param: &str,
    raw: Option<&str>,
    choices: &[(&str, T)],
) -> Result<Option<T>, QueryError> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let found = choices.iter().find(|(name, _)| *name == raw);
    found.map(|(_, value)| Some(*value)).ok_or_else(|| {
        let names: Vec<&str> = choices.iter().map(|(name, _)| *name).collect();
        QueryError(format!("{param} must be one of: {}", names.join(", ")))
    })
}

/// The fields one list can be sorted by. A closed set, so a client never
/// names a column.
pub trait SortField: Copy + 'static {
    /// The names clients use, in the order they are documented.
    const NAMES: &'static [&'static str];

    fn parse(name: &str) -> Option<Self>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

/// How a list is ordered. Rows with the same value follow their id in the
/// same direction, so no row repeats or goes missing between pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort<F> {
    pub field: F,
    pub direction: Direction,
}

impl<F> Sort<F> {
    pub fn asc(field: F) -> Self {
        Self {
            field,
            direction: Direction::Asc,
        }
    }

    pub fn desc(field: F) -> Self {
        Self {
            field,
            direction: Direction::Desc,
        }
    }
}

impl<F: SortField> Sort<F> {
    /// `<field>,asc` or `<field>,desc`, case included; `default` when absent
    /// or empty.
    pub fn parse(raw: Option<&str>, default: Self) -> Result<Self, QueryError> {
        let Some(raw) = raw.filter(|r| !r.is_empty()) else {
            return Ok(default);
        };
        let parsed = raw.split_once(',').and_then(|(field, direction)| {
            let field = F::parse(field)?;
            match direction {
                "asc" => Some(Self::asc(field)),
                "desc" => Some(Self::desc(field)),
                _ => None,
            }
        });
        parsed.ok_or_else(|| {
            QueryError(format!(
                "sort must be <field>,asc or <field>,desc; fields: {}",
                F::NAMES.join(", ")
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 86_400_000;

    fn message<T: std::fmt::Debug>(r: Result<T, QueryError>) -> String {
        r.unwrap_err().to_string()
    }

    #[test]
    fn a_choice_is_one_of_the_names() {
        let choices = [("on", true), ("off", false)];
        assert_eq!(one_of("state", Some("off"), &choices).unwrap(), Some(false));
        assert_eq!(one_of("state", None, &choices).unwrap(), None);
        assert_eq!(one_of("state", Some(""), &choices).unwrap(), None);
        assert_eq!(
            message(one_of("state", Some("On"), &choices)),
            "state must be one of: on, off"
        );
    }

    #[test]
    fn a_page_request_stays_within_its_bounds() {
        let last = PageRequest::new(1_000, 100).unwrap();
        assert_eq!((last.offset(), last.limit()), (100_000, 100));
        assert_eq!(PageRequest::new(0, 0).unwrap(), PageRequest::default());
        assert_eq!(PageRequest::default().size(), 20, "size 0 is the default");
        assert_eq!(
            message(PageRequest::new(1_001, 1)),
            "page must be between 0 and 1000"
        );
        assert_eq!(
            message(PageRequest::new(0, 101)),
            "size must be between 0 and 100"
        );
    }

    #[test]
    fn a_page_keeps_its_numbers_when_mapped() {
        let request = PageRequest::new(2, 5).unwrap();
        let page = Page::new(vec![1, 2], &request, 12).map(|n| n * 10);
        assert_eq!(
            page,
            Page {
                items: vec![10, 20],
                page: 2,
                size: 5,
                total_elements: 12
            }
        );
    }

    #[test]
    fn a_period_covers_whole_days_in_utc() {
        let one_day = Period::parse(Some("1970-01-02"), Some("1970-01-02")).unwrap();
        assert_eq!(one_day.start_ms(), Some(DAY_MS));
        assert_eq!(one_day.end_ms(), Some(2 * DAY_MS));
        assert_eq!(
            Period::parse(Some(""), Some("")).unwrap(),
            Period::default(),
            "an empty form field is an absent one"
        );
        assert_eq!(
            Period::parse(None, Some("1970-01-01")).unwrap().end_ms(),
            Some(DAY_MS)
        );
        assert!(Period::parse(Some("2024-02-29"), None).is_ok());
    }

    #[test]
    fn a_period_refuses_other_formats_and_a_reversed_range() {
        for bad in [
            "yesterday",
            "2026-1-1",
            "2026-02-29",
            "2026-01-01T00:00:00Z",
            " 2026-01-01",
            "+2026-01-01",
            "-0001-01-01",
            "+202-01-01",
        ] {
            assert_eq!(
                message(Period::parse(Some(bad), None)),
                "dates use YYYY-MM-DD",
                "{bad:?}"
            );
        }
        assert_eq!(
            message(Period::parse(None, Some("9999-12-31"))),
            "dates use YYYY-MM-DD",
            "its end cannot be written"
        );
        // It may still be the first day.
        assert!(Period::parse(Some("9999-12-31"), None).is_ok());
        assert_eq!(
            message(Period::parse(Some("2026-01-02"), Some("2026-01-01"))),
            "from must not be after to"
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Field {
        CreatedAt,
        Name,
    }

    impl SortField for Field {
        const NAMES: &'static [&'static str] = &["createdAt", "name"];

        fn parse(name: &str) -> Option<Self> {
            match name {
                "createdAt" => Some(Self::CreatedAt),
                "name" => Some(Self::Name),
                _ => None,
            }
        }
    }

    #[test]
    fn a_sort_is_one_of_the_listed_fields_and_a_direction() {
        let default = Sort::desc(Field::CreatedAt);
        for absent in [None, Some("")] {
            assert_eq!(Sort::parse(absent, default), Ok(default));
        }
        assert_eq!(
            Sort::parse(Some("name,asc"), default),
            Ok(Sort::asc(Field::Name))
        );
        for bad in [
            "createdAt",
            "createdAt,DESC",
            "createdat,asc",
            "title,asc",
            "createdAt,asc,name",
            "createdAt, asc",
        ] {
            assert_eq!(
                message(Sort::parse(Some(bad), default)),
                "sort must be <field>,asc or <field>,desc; fields: createdAt, name",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn search_text_is_trimmed_and_counted_in_characters() {
        assert_eq!(SearchText::parse(" cat ").unwrap().as_str(), "cat");
        assert!(SearchText::parse(&"가".repeat(100)).is_ok());
        for bad in ["", "  ", &"가".repeat(101)] {
            assert_eq!(
                message(SearchText::parse(bad)),
                "q must be 1 to 100 characters"
            );
        }
    }
}
