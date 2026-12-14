//! Password sources and server authentication hashes.

use std::{fmt, fs::File, io::Read, path::Path};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const BCRYPT_MAX_BYTES: usize = 72;
const MAX_PASSWORD_FILE_BYTES: u64 = 4096;

/// Only explicit inline values are serializable. Reading an environment
/// variable or file must never cause its contents to be saved to TOML.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Password {
    inline: Option<String>,
    #[serde(skip)]
    external: Option<String>,
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        })
    }
}

impl From<&str> for Password {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}

impl From<String> for Password {
    fn from(value: String) -> Self {
        Self {
            inline: Some(value),
            external: None,
        }
    }
}

impl Password {
    pub(crate) fn is_omitted(&self) -> bool {
        self.inline.is_none()
    }

    /// Effective password after `Config::prepare`.
    pub fn as_str(&self) -> &str {
        self.inline
            .as_deref()
            .or(self.external.as_deref())
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    pub(crate) fn validate(
        &self,
        env: Option<&str>,
        file: Option<&str>,
        scope: &str,
    ) -> Result<()> {
        let sources = [self.inline.as_deref(), env, file];
        if sources.into_iter().flatten().count() > 1 {
            return Err(Error::Invalid(format!(
                "{scope}: set only one of password, password_env or password_file"
            )));
        }
        if env.is_some_and(|name| name.trim().is_empty() || name.contains(['=', '\0'])) {
            return Err(Error::Invalid(format!(
                "{scope}: invalid password_env name"
            )));
        }
        if file.is_some_and(|path| path.trim().is_empty() || path.contains('\0')) {
            return Err(Error::Invalid(format!(
                "{scope}: invalid password_file path"
            )));
        }
        Ok(())
    }

    pub(crate) fn resolve(
        &mut self,
        env: Option<&str>,
        file: Option<&str>,
        dir: &Path,
        scope: &str,
    ) -> Result<()> {
        self.external = None;
        let value = if let Some(name) = env {
            std::env::var(name).map_err(|_| {
                Error::Invalid(format!(
                    "{scope}: password_env variable '{name}' is missing or not UTF-8"
                ))
            })?
        } else if let Some(path) = file {
            read_password_file(&dir.join(path), scope)?
        } else {
            return Ok(());
        };
        if value.is_empty() {
            return Err(Error::Invalid(format!(
                "{scope}: external password is empty"
            )));
        }
        self.external = Some(value);
        Ok(())
    }

    pub(crate) fn validate_inline_connection(&self) -> Result<()> {
        if self.inline.as_deref() == Some("") {
            return Err(Error::Invalid(
                "client.password cannot be empty; omit it to prompt".into(),
            ));
        }
        Self::check_connection_length(self.inline.as_deref().unwrap_or_default())
    }

    pub(crate) fn validate_connection(&self) -> Result<()> {
        Self::check_connection_length(self.as_str())
    }

    fn check_connection_length(value: &str) -> Result<()> {
        if value.len() > BCRYPT_MAX_BYTES {
            return Err(Error::Invalid(
                "client password exceeds bcrypt's 72-byte limit".into(),
            ));
        }
        Ok(())
    }
}

fn read_password_file(path: &Path, scope: &str) -> Result<String> {
    let read_error = |e: std::io::Error| {
        Error::Invalid(format!(
            "{scope}: could not read password_file '{}': {e}",
            path.display()
        ))
    };
    let file = File::open(path).map_err(read_error)?;
    let mut value = String::new();
    file.take(MAX_PASSWORD_FILE_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(read_error)?;
    if value.len() as u64 > MAX_PASSWORD_FILE_BYTES {
        return Err(Error::Invalid(format!(
            "{scope}: password_file exceeds {MAX_PASSWORD_FILE_BYTES} bytes"
        )));
    }
    // Accept the line ending added by text editors without trimming spaces.
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.contains(['\r', '\n']) {
        return Err(Error::Invalid(format!(
            "{scope}: password_file must contain one line"
        )));
    }
    Ok(value)
}

/// Produces a bcrypt hash. An empty password is stored as an empty hash,
/// which means "no server password configured". bcrypt only consumes the
/// first 72 bytes, so longer passwords are rejected instead of truncated.
pub fn hash_password(password: &str) -> Result<String> {
    if password.is_empty() {
        return Ok(String::new());
    }
    if password.len() > BCRYPT_MAX_BYTES {
        return Err(Error::Password(
            "bcrypt passwords are limited to 72 bytes".into(),
        ));
    }
    bcrypt::hash(password, bcrypt::DEFAULT_COST).map_err(|error| Error::Password(error.to_string()))
}

/// Verifies a password against the stored hash. A malformed or empty hash
/// never matches a non-empty password; an empty hash matches only an empty
/// password.
pub fn verify_password(password: &str, stored_hash: &str) -> bool {
    if stored_hash.is_empty() {
        return password.is_empty();
    }
    bcrypt::verify(password, stored_hash).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_a_bcrypt_hash() {
        let hash = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &hash));
        assert!(!verify_password("wrong", &hash));
    }

    #[test]
    fn empty_hash_means_no_password() {
        assert!(verify_password("", ""));
        assert!(!verify_password("anything", ""));
        assert_eq!(hash_password("").unwrap(), "");
    }

    #[test]
    fn malformed_hash_never_matches() {
        assert!(!verify_password("anything", "not-a-bcrypt-hash"));
    }

    #[test]
    fn passwords_longer_than_bcrypt_support_are_rejected() {
        assert!(hash_password(&"x".repeat(73)).is_err());
        assert!(hash_password(&"x".repeat(72)).is_ok());
    }
}
