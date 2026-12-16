//! Renders JavaScript-heavy pages with a headless Chromium (`--dump-dom`).
//!
//! The browser sends all of its traffic (the page, redirects, subresources, scripts'
//! requests, WebSockets) through the `web_fetch` proxy, which refuses local and private
//! addresses and applies the session's network policy. See [`crate::egress`].

use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use url::Url;

use crate::http::PROXY_REFUSED;
use crate::http::check_url;

/// Environment variable naming the browser binary, overriding the `PATH` search.
pub const CHROMIUM_ENV_VAR: &str = "CODEX_CHROMIUM";
const CANDIDATES: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "chrome",
    "headless_shell",
    "chrome-headless-shell",
    "microsoft-edge",
];
/// Virtual time the page gets to run its scripts before the DOM is dumped.
const VIRTUAL_TIME_BUDGET_MS: u32 = 8_000;
const RENDER_TIMEOUT: Duration = Duration::from_secs(45);

/// Browser binaries behind distribution wrapper scripts. The wrappers add nothing
/// needed for headless use and fail on some installations, so the binary is preferred.
const DIRECT_BINARIES: &[&str] = &[
    "/usr/lib/chromium/chromium",
    "/usr/lib/chromium-browser/chromium-browser",
];

/// Finds a Chromium-based browser: `$CODEX_CHROMIUM`, then well-known names on `PATH`.
pub(crate) fn find_chromium() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CHROMIUM_ENV_VAR).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    if let Some(binary) = DIRECT_BINARIES
        .iter()
        .map(PathBuf::from)
        .find(|path| is_executable(path))
    {
        return Some(binary);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        CANDIDATES
            .iter()
            .map(|name| dir.join(name))
            .find(|candidate| is_executable(candidate))
    })
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Loads `url` in a fresh headless browser profile, with all traffic going through
/// `proxy_url`, and returns the serialized DOM.
pub(crate) async fn render(
    chromium: &Path,
    url: &Url,
    proxy_url: &str,
    max_bytes: usize,
) -> Result<String, String> {
    check_url(url)?;
    render_unchecked(chromium, url, proxy_url, max_bytes).await
}

/// [`render`] without the URL check, so tests can exercise the proxy's own checks.
pub(crate) async fn render_unchecked(
    chromium: &Path,
    url: &Url,
    proxy_url: &str,
    max_bytes: usize,
) -> Result<String, String> {
    // A throwaway profile: no cookies, logins or extensions of the user's browser. It is
    // declared before the process group guard, so it is removed after the browser is killed.
    let profile = tempfile::Builder::new()
        .prefix("codex-web-fetch-")
        .tempdir()
        .map_err(|err| format!("could not create a browser profile directory: {err}"))?;
    let mut command = Command::new(chromium);
    command
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-background-networking")
        .arg("--disable-sync")
        .arg("--disable-dev-shm-usage")
        .arg("--mute-audio")
        .arg("--hide-scrollbars")
        // Everything through the policy proxy. Chromium bypasses proxies for loopback
        // addresses unless told otherwise; QUIC and WebRTC UDP would bypass the proxy.
        .arg(format!("--proxy-server={proxy_url}"))
        .arg("--proxy-bypass-list=<-loopback>")
        .arg("--disable-quic")
        .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .arg(format!("--virtual-time-budget={VIRTUAL_TIME_BUDGET_MS}"))
        .arg("--dump-dom")
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // Its own process group, so that renderer and helper processes can be killed too.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|err| {
        format!(
            "could not start {} ({err}); set {CHROMIUM_ENV_VAR} to a Chromium or Chrome binary",
            chromium.display()
        )
    })?;
    let _group = ProcessGroupGuard(child.id());
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "could not read the browser output".to_string())?;
    let read_and_wait = async {
        let mut dom = Vec::new();
        let mut limited = (&mut stdout).take(u64::try_from(max_bytes).unwrap_or(u64::MAX));
        limited
            .read_to_end(&mut dom)
            .await
            .map_err(|err| format!("could not read the browser output: {err}"))?;
        drop(stdout);
        let status = child
            .wait()
            .await
            .map_err(|err| format!("the browser failed: {err}"))?;
        Ok::<_, String>((dom, status))
    };
    let (dom, status) = tokio::time::timeout(RENDER_TIMEOUT, read_and_wait)
        .await
        .map_err(|_| {
            format!(
                "rendering timed out after {} seconds",
                RENDER_TIMEOUT.as_secs()
            )
        })??;
    if dom.is_empty() {
        return Err(format!(
            "the browser returned no page (exit status {status}); the site may be unreachable or blocked by the network policy"
        ));
    }
    let dom = String::from_utf8_lossy(&dom).into_owned();
    if let Some(code) = network_error_code(&dom) {
        return Err(if code.contains("TUNNEL") || code.contains("PROXY") {
            format!("the browser could not load {url}: {PROXY_REFUSED} ({code})")
        } else {
            format!("the browser could not load {url} ({code})")
        });
    }
    Ok(dom)
}

/// Kills the browser's process group when rendering ends, however it ends.
struct ProcessGroupGuard(Option<u32>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0 {
            let _ = codex_utils_pty::process_group::kill_process_group(pgid);
        }
    }
}

/// The `net::ERR_*` code if `dom` is Chromium's network error page.
fn network_error_code(dom: &str) -> Option<String> {
    if !(dom.contains("id=\"main-frame-error\"") || dom.contains("class=\"neterror\"")) {
        return None;
    }
    let start = dom.find("ERR_")?;
    let code: String = dom[start..]
        .chars()
        .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    Some(code)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn recognizes_network_error_pages() {
        let page = r#"<html><body class="neterror"><div id="main-frame-error"><div class="error-code">ERR_TUNNEL_CONNECTION_FAILED</div></div></body></html>"#;
        assert_eq!(
            network_error_code(page).as_deref(),
            Some("ERR_TUNNEL_CONNECTION_FAILED")
        );
        assert_eq!(
            network_error_code("<html><body><p>ERR_SOMETHING in an article</p></body></html>"),
            None
        );
    }
}
