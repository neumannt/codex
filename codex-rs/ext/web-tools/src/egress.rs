//! Where `web_fetch` traffic leaves the machine.
//!
//! `web_fetch` runs in the harness, outside the sandbox, so its requests must obey the same
//! network rules as sandboxed commands. All of them (plain fetches and everything a headless
//! browser loads) therefore go through an HTTP proxy that checks every connection:
//!
//! - When the session runs a managed network proxy for sandboxed commands, that proxy is
//!   used. Its domain allow/deny lists, approvals and local-address rules then apply to
//!   `web_fetch` as well.
//! - Otherwise a private proxy of the same kind is started on first use. It allows every
//!   domain but refuses connections to local and private addresses. The check happens when
//!   the proxy connects, after name resolution, so DNS rebinding does not get around it.

use std::path::PathBuf;
use std::sync::Mutex;

use codex_core::config::NetworkProxySpec;
use codex_core::config::StartedNetworkProxy;
use codex_network_proxy::LocalBindingPolicy;
use codex_network_proxy::ManagedProxyRouting;
use codex_network_proxy::NetworkMode;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyAuditMetadata;
use codex_network_proxy::NetworkProxyConfig;
use codex_protocol::models::PermissionProfile;
use tokio::sync::OnceCell;

use crate::http;

/// Which proxy a step's `web_fetch` uses.
#[derive(Clone, Debug)]
pub(crate) enum EgressRoute {
    /// The session's managed network proxy.
    Managed(NetworkProxy),
    /// The private proxy that only refuses local and private addresses.
    Private,
}

impl EgressRoute {
    /// Whether the proxy intercepts HTTPS with its own certificate authority. A headless
    /// browser cannot be told to trust it without weakening certificate checks, so
    /// rendering is unavailable then.
    pub(crate) fn intercepts_tls(&self) -> bool {
        match self {
            EgressRoute::Managed(proxy) => proxy.managed_mitm_ca_trust_bundle_path().is_some(),
            EgressRoute::Private => false,
        }
    }
}

/// A resolved route: the proxy URL plus an HTTP client that uses it.
#[derive(Clone)]
pub(crate) struct Egress {
    pub(crate) proxy_url: String,
    pub(crate) client: reqwest::Client,
}

#[derive(Clone, PartialEq, Eq)]
struct ClientKey {
    proxy_url: String,
    ca_bundle: Option<PathBuf>,
}

/// Process-wide egress state: the private proxy (started lazily) and the most recent
/// client, which is reused while the proxy stays the same.
#[derive(Default)]
pub(crate) struct EgressState {
    private_proxy: OnceCell<Result<StartedNetworkProxy, String>>,
    client: Mutex<Option<(ClientKey, reqwest::Client)>>,
}

impl EgressState {
    pub(crate) async fn resolve(&self, route: &EgressRoute) -> Result<Egress, String> {
        let key = match route {
            EgressRoute::Managed(proxy) => ClientKey {
                proxy_url: format!("http://{}", proxy.http_addr()),
                ca_bundle: proxy
                    .managed_mitm_ca_trust_bundle_path()
                    .map(|path| path.to_path_buf()),
            },
            EgressRoute::Private => {
                let started = self
                    .private_proxy
                    .get_or_init(start_private_proxy)
                    .await
                    .as_ref()
                    .map_err(Clone::clone)?;
                ClientKey {
                    proxy_url: format!("http://{}", started.proxy().http_addr()),
                    ca_bundle: None,
                }
            }
        };
        let mut cached = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_key, client)) = cached.as_ref()
            && *cached_key == key
        {
            return Ok(Egress {
                proxy_url: key.proxy_url,
                client: client.clone(),
            });
        }
        let client = http::fetch_client(&key.proxy_url, key.ca_bundle.as_deref())?;
        *cached = Some((key.clone(), client.clone()));
        Ok(Egress {
            proxy_url: key.proxy_url,
            client,
        })
    }
}

/// Configuration of the private proxy: every domain, no local or private addresses.
fn private_proxy_config() -> NetworkProxyConfig {
    let mut config = NetworkProxyConfig {
        enabled: true,
        mode: NetworkMode::Full,
        enable_socks5: false,
        enable_socks5_udp: false,
        // Chain to the user's own HTTP(S)_PROXY, as sandboxed commands would.
        allow_upstream_proxy: true,
        allow_local_binding: Some(false),
        ..NetworkProxyConfig::default()
    };
    config.set_allowed_domains(vec!["*".to_string()]);
    config
}

async fn start_private_proxy() -> Result<StartedNetworkProxy, String> {
    let profile = PermissionProfile::Disabled;
    let spec = NetworkProxySpec::from_config_and_constraints(
        private_proxy_config(),
        /*requirements*/ None,
        &profile,
    )
    .map_err(|err| format!("could not configure the web_fetch proxy: {err}"))?;
    spec.start_proxy(
        &profile,
        ManagedProxyRouting::DedicatedListeners,
        LocalBindingPolicy::DefaultFalse,
        /*policy_decider*/ None,
        /*blocked_request_observer*/ None,
        /*enable_network_approval_flow*/ false,
        NetworkProxyAuditMetadata::default(),
    )
    .await
    .map_err(|err| {
        tracing::warn!("could not start the web_fetch proxy: {err}");
        format!("could not start the web_fetch proxy: {err}")
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use url::Url;

    use super::*;

    /// A local HTTP server that answers every request with "secret". Dropping or sending on
    /// the returned sender stops it; the task then yields the number of connections served.
    async fn local_server() -> (
        u16,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<usize>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut served = 0;
            loop {
                let mut stream = tokio::select! {
                    _ = &mut stop_rx => return served,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(_) => return served,
                    },
                };
                served += 1;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\nsecret")
                    .await;
            }
        });
        (port, stop_tx, task)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn private_proxy_refuses_local_addresses() {
        let state = EgressState::default();
        let egress = state.resolve(&EgressRoute::Private).await.unwrap();
        let (port, stop, server) = local_server().await;
        // `check_url` would refuse these early; call the client directly to test the proxy.
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("https://127.0.0.1:{port}/"),
        ] {
            let result =
                http::fetch_unchecked(&egress.client, &Url::parse(&url).unwrap(), 1024).await;
            let error = result.err().unwrap_or_else(|| panic!("{url} was fetched"));
            assert!(error.contains("network proxy"), "{url}: {error}");
        }
        drop(stop);
        assert_eq!(server.await.unwrap(), 0, "the local server was reached");
    }

    /// Needs internet access (and Chromium for the rendering part):
    /// `cargo test -p codex-web-tools-extension -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn private_proxy_reaches_public_sites() {
        let state = EgressState::default();
        let egress = state.resolve(&EgressRoute::Private).await.unwrap();
        let url = Url::parse("https://example.com/").unwrap();
        let page = http::fetch(&egress.client, &url, 1 << 20).await.unwrap();
        assert!(page.status.is_success());
        assert!(String::from_utf8_lossy(&page.body).contains("Example Domain"));

        if let Some(chromium) = crate::render::find_chromium() {
            let dom = crate::render::render(&chromium, &url, &egress.proxy_url, 1 << 20)
                .await
                .unwrap();
            assert!(dom.contains("Example Domain"), "{dom}");
        }
    }

    /// Needs Chromium: `cargo test -p codex-web-tools-extension -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn browser_traffic_goes_through_the_proxy() {
        let chromium = crate::render::find_chromium().expect("no Chromium found");
        let state = EgressState::default();
        let egress = state.resolve(&EgressRoute::Private).await.unwrap();
        let (port, stop, server) = local_server().await;
        // Chromium sends loopback requests directly unless `<-loopback>` is passed; then
        // they reach the proxy, which refuses them.
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("https://127.0.0.1:{port}/"),
        ] {
            let url = Url::parse(&url).unwrap();
            let result =
                crate::render::render_unchecked(&chromium, &url, &egress.proxy_url, 1 << 20).await;
            if let Ok(dom) = &result {
                assert!(!dom.contains("secret"), "{url}: {dom}");
            }
        }
        drop(stop);
        assert_eq!(server.await.unwrap(), 0, "the local server was reached");
    }
}
