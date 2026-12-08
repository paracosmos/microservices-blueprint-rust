//! A wrapper that keeps secrets out of logs and `Debug` output.

use std::fmt;

use serde::Deserialize;

/// A value that must never be printed, such as a password or a database URL
/// that carries credentials. Read it with [`Secret::expose`].
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Returns the inner value. Call this only where the value is used,
    /// for example when opening a connection.
    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_value() {
        let s = Secret::new("postgres://u:p@h/db".to_string());
        assert_eq!(format!("{s:?}"), "Secret(***)");
        assert_eq!(s.expose(), "postgres://u:p@h/db");
    }
}
