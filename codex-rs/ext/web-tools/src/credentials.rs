//! Storage of web search API keys in `<codex_home>/web_search.json`.
//!
//! The file is kept apart from `auth.json` (which `login`/`logout` rewrite) and from
//! `config.toml` (which people copy around). It is created with mode 0600, and
//! `cortecs/install.sh --protect-secrets` hides it from the sandbox. Environment
//! variables (`BRAVE_API_KEY`, `KAGI_API_KEY`) take precedence over stored keys.

use std::fmt;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

pub const CREDENTIALS_FILE_NAME: &str = "web_search.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchBackend {
    Brave,
    Kagi,
}

impl SearchBackend {
    pub const ALL: [SearchBackend; 2] = [SearchBackend::Brave, SearchBackend::Kagi];

    pub fn display_name(self) -> &'static str {
        match self {
            SearchBackend::Brave => "Brave Search",
            SearchBackend::Kagi => "Kagi",
        }
    }

    pub fn env_var(self) -> &'static str {
        match self {
            SearchBackend::Brave => "BRAVE_API_KEY",
            SearchBackend::Kagi => "KAGI_API_KEY",
        }
    }

    /// Where users obtain an API key.
    pub fn key_url(self) -> &'static str {
        match self {
            SearchBackend::Brave => "https://api-dashboard.search.brave.com",
            SearchBackend::Kagi => "https://kagi.com/settings?p=api",
        }
    }
}

impl fmt::Display for SearchBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SearchBackend::Brave => "brave",
            SearchBackend::Kagi => "kagi",
        })
    }
}

impl FromStr for SearchBackend {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "brave" => Ok(SearchBackend::Brave),
            "kagi" => Ok(SearchBackend::Kagi),
            other => Err(format!(
                "unknown web search backend `{other}` (expected `brave` or `kagi`)"
            )),
        }
    }
}

/// Contents of `web_search.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchCredentials {
    /// The backend to use when keys for several backends are available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<SearchBackend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brave_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kagi_api_key: Option<String>,
}

impl WebSearchCredentials {
    pub fn stored_key(&self, backend: SearchBackend) -> Option<&str> {
        match backend {
            SearchBackend::Brave => self.brave_api_key.as_deref(),
            SearchBackend::Kagi => self.kagi_api_key.as_deref(),
        }
        .filter(|key| !key.trim().is_empty())
    }

    fn stored_key_mut(&mut self, backend: SearchBackend) -> &mut Option<String> {
        match backend {
            SearchBackend::Brave => &mut self.brave_api_key,
            SearchBackend::Kagi => &mut self.kagi_api_key,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Environment,
    File,
}

/// The backend and key that `web_search` uses.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedSearch {
    pub backend: SearchBackend,
    pub api_key: String,
    pub source: KeySource,
}

impl fmt::Debug for ResolvedSearch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSearch")
            .field("backend", &self.backend)
            .field("api_key", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

pub fn credentials_path(codex_home: &Path) -> PathBuf {
    codex_home.join(CREDENTIALS_FILE_NAME)
}

/// Reads `web_search.json`; a missing file yields empty credentials.
pub fn load(codex_home: &Path) -> io::Result<WebSearchCredentials> {
    let path = credentials_path(codex_home);
    match std::fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {err}", path.display()),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(WebSearchCredentials::default()),
        Err(err) => Err(err),
    }
}

/// Stores `api_key` for `backend` and makes it the active backend.
///
/// Fails if the existing file cannot be read, rather than overwriting the other keys in it.
pub fn save_api_key(codex_home: &Path, backend: SearchBackend, api_key: &str) -> io::Result<()> {
    let mut credentials = load(codex_home)?;
    *credentials.stored_key_mut(backend) = Some(api_key.trim().to_string());
    credentials.backend = Some(backend);
    store(codex_home, &credentials)
}

/// Makes `backend` the active backend without changing stored keys.
pub fn select_backend(codex_home: &Path, backend: SearchBackend) -> io::Result<()> {
    let mut credentials = load(codex_home)?;
    credentials.backend = Some(backend);
    store(codex_home, &credentials)
}

/// Removes the stored key for `backend`. Returns whether a key was removed.
pub fn remove_api_key(codex_home: &Path, backend: SearchBackend) -> io::Result<bool> {
    let mut credentials = load(codex_home)?;
    let removed = credentials.stored_key_mut(backend).take().is_some();
    if credentials.backend == Some(backend) {
        credentials.backend = SearchBackend::ALL
            .into_iter()
            .find(|other| credentials.stored_key(*other).is_some());
    }
    if credentials == WebSearchCredentials::default() {
        match std::fs::remove_file(credentials_path(codex_home)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    } else {
        store(codex_home, &credentials)?;
    }
    Ok(removed)
}

/// Picks the backend and key for `web_search`, or `None` if no key is configured.
///
/// The selected backend is tried first, then Brave, then Kagi. For each backend the
/// environment variable wins over the stored key.
pub fn resolve(codex_home: &Path) -> Option<ResolvedSearch> {
    let credentials = load(codex_home).unwrap_or_else(|err| {
        tracing::warn!("ignoring unreadable web search credentials: {err}");
        WebSearchCredentials::default()
    });
    resolve_with(&credentials, |name| std::env::var(name).ok())
}

fn resolve_with(
    credentials: &WebSearchCredentials,
    env: impl Fn(&str) -> Option<String>,
) -> Option<ResolvedSearch> {
    credentials
        .backend
        .into_iter()
        .chain(SearchBackend::ALL)
        .find_map(|backend| {
            if let Some(api_key) = env(backend.env_var()).filter(|key| !key.trim().is_empty()) {
                return Some(ResolvedSearch {
                    backend,
                    api_key: api_key.trim().to_string(),
                    source: KeySource::Environment,
                });
            }
            credentials
                .stored_key(backend)
                .map(|api_key| ResolvedSearch {
                    backend,
                    api_key: api_key.trim().to_string(),
                    source: KeySource::File,
                })
        })
}

fn store(codex_home: &Path, credentials: &WebSearchCredentials) -> io::Result<()> {
    std::fs::create_dir_all(codex_home)?;
    let path = credentials_path(codex_home);
    let mut contents = serde_json::to_string_pretty(credentials)?;
    contents.push('\n');
    // Write to a private temporary file in the same directory, then rename, so the
    // key is never readable by others and a crash never leaves a truncated file.
    let mut file = tempfile::Builder::new()
        .prefix(".web_search.json.")
        .tempfile_in(codex_home)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(&path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn save_select_and_remove_round_trip() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load(home.path()).unwrap(), WebSearchCredentials::default());

        save_api_key(home.path(), SearchBackend::Brave, " brave-key \n").unwrap();
        save_api_key(home.path(), SearchBackend::Kagi, "kagi-key").unwrap();
        assert_eq!(
            load(home.path()).unwrap(),
            WebSearchCredentials {
                backend: Some(SearchBackend::Kagi),
                brave_api_key: Some("brave-key".into()),
                kagi_api_key: Some("kagi-key".into()),
            }
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(credentials_path(home.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(remove_api_key(home.path(), SearchBackend::Kagi).unwrap());
        assert_eq!(
            load(home.path()).unwrap().backend,
            Some(SearchBackend::Brave)
        );
        assert!(remove_api_key(home.path(), SearchBackend::Brave).unwrap());
        assert!(!credentials_path(home.path()).exists());
        assert!(!remove_api_key(home.path(), SearchBackend::Brave).unwrap());
    }

    #[test]
    fn save_keeps_an_unreadable_file() {
        let home = tempfile::tempdir().unwrap();
        let path = credentials_path(home.path());
        std::fs::write(&path, "{ not json").unwrap();
        assert!(save_api_key(home.path(), SearchBackend::Brave, "key").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn resolve_prefers_selected_backend_and_environment() {
        let credentials = WebSearchCredentials {
            backend: Some(SearchBackend::Kagi),
            brave_api_key: Some("brave-file".into()),
            kagi_api_key: Some("kagi-file".into()),
        };
        let no_env = |_: &str| None;
        assert_eq!(
            resolve_with(&credentials, no_env),
            Some(ResolvedSearch {
                backend: SearchBackend::Kagi,
                api_key: "kagi-file".into(),
                source: KeySource::File,
            })
        );

        let kagi_env = |name: &str| (name == "KAGI_API_KEY").then(|| "kagi-env".to_string());
        assert_eq!(
            resolve_with(&credentials, kagi_env).map(|r| (r.api_key, r.source)),
            Some(("kagi-env".to_string(), KeySource::Environment))
        );

        // Without a selection, Brave comes first; an env key alone is enough.
        let brave_env = |name: &str| (name == "BRAVE_API_KEY").then(|| "brave-env".to_string());
        assert_eq!(
            resolve_with(&WebSearchCredentials::default(), brave_env).map(|r| r.backend),
            Some(SearchBackend::Brave)
        );
        assert_eq!(resolve_with(&WebSearchCredentials::default(), no_env), None);
    }
}
