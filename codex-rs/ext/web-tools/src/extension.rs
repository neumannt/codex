use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use codex_core::StepNetworkProxy;
use codex_core::config::Config;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolContributor;
use codex_extension_api::ToolExecutor;
use codex_protocol::config_types::WebSearchMode;

use crate::credentials;
use crate::egress::EgressRoute;
use crate::egress::EgressState;
use crate::http;
use crate::render;
use crate::tools::PageCache;
use crate::tools::WebFetchTool;
use crate::tools::WebSearchTool;

/// Per-thread settings derived from the config.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WebToolsConfig {
    /// True only for the cortecs provider, and only when the sandbox has network access.
    enabled: bool,
    /// Whether a network policy (managed proxy) is configured for sandboxed commands.
    network_policy_configured: bool,
    codex_home: PathBuf,
}

impl From<&Config> for WebToolsConfig {
    fn from(config: &Config) -> Self {
        // Other providers are offered the hosted `web_search` tool (see
        // `ProviderCapabilities::from_config`); cortecs is the one without it, and a
        // second tool of the same name would confuse the model.
        Self {
            enabled: config.model_provider.is_cortecs()
                && config.permissions.network_sandbox_policy().is_enabled(),
            network_policy_configured: config.permissions.network.is_some(),
            codex_home: config.codex_home.to_path_buf(),
        }
    }
}

/// State shared by all threads: search client, web_fetch proxy, browser location, page cache.
struct Shared {
    api_client: reqwest::Client,
    egress: Arc<EgressState>,
    chromium: Option<PathBuf>,
    cache: Arc<PageCache>,
}

#[derive(Default)]
struct WebToolsExtension {
    shared: OnceLock<Option<Shared>>,
}

impl WebToolsExtension {
    fn shared(&self) -> Option<&Shared> {
        self.shared
            .get_or_init(|| match http::api_client() {
                Ok(api_client) => Some(Shared {
                    api_client,
                    egress: Arc::default(),
                    chromium: render::find_chromium(),
                    cache: Arc::default(),
                }),
                Err(err) => {
                    tracing::warn!("web tools disabled: could not create HTTP client: {err}");
                    None
                }
            })
            .as_ref()
    }
}

impl ThreadLifecycleContributor<Config> for WebToolsExtension {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input
                .thread_store
                .insert(WebToolsConfig::from(input.config));
        })
    }
}

impl ConfigContributor<Config> for WebToolsExtension {
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        _previous_config: &Config,
        new_config: &Config,
    ) {
        thread_store.insert(WebToolsConfig::from(new_config));
    }
}

impl ToolContributor for WebToolsExtension {
    fn tools_for_step(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        step_store: &ExtensionData,
    ) -> Vec<Arc<dyn for<'call> ToolExecutor<ToolCall<'call>>>> {
        let Some(config) = thread_store.get::<WebToolsConfig>() else {
            return Vec::new();
        };
        // `web_search = "disabled"` in config.toml turns both tools off.
        if !config.enabled
            || step_store
                .get::<WebSearchMode>()
                .is_some_and(|mode| *mode == WebSearchMode::Disabled)
        {
            return Vec::new();
        }
        let Some(shared) = self.shared() else {
            return Vec::new();
        };
        let mut tools: Vec<Arc<dyn for<'call> ToolExecutor<ToolCall<'call>>>> = Vec::new();
        // Read on every step so that a key saved with /websearch applies immediately.
        if let Some(search) = credentials::resolve(&config.codex_home) {
            tools.push(Arc::new(WebSearchTool {
                client: shared.api_client.clone(),
                search,
            }));
        }
        if let Some(route) = egress_route(&config, step_store) {
            let chromium = shared.chromium.clone().filter(|_| !route.intercepts_tls());
            tools.push(Arc::new(WebFetchTool {
                route,
                egress: Arc::clone(&shared.egress),
                chromium,
                cache: Arc::clone(&shared.cache),
            }));
        }
        tools
    }
}

/// The proxy `web_fetch` uses in this step, or `None` if it cannot be offered safely.
fn egress_route(config: &WebToolsConfig, step_store: &ExtensionData) -> Option<EgressRoute> {
    let Some(step_proxy) = step_store.get::<StepNetworkProxy>() else {
        // The host did not say which proxy sandboxed commands use. Without a network
        // policy the private proxy is right; with one, web_fetch would bypass it.
        if config.network_policy_configured {
            tracing::warn!("web_fetch disabled: the network proxy of this step is unknown");
            return None;
        }
        return Some(EgressRoute::Private);
    };
    match &step_proxy.0 {
        None => Some(EgressRoute::Private),
        // The shared Windows ingress identifies sandboxed processes by their security
        // identifier, which the harness process does not carry.
        Some(proxy)
            if cfg!(windows)
                && proxy.managed_proxy_routing()
                    == codex_network_proxy::ManagedProxyRouting::SharedIngress =>
        {
            tracing::warn!(
                "web_fetch disabled: the managed network proxy is not reachable from the harness on Windows"
            );
            None
        }
        Some(proxy) => Some(EgressRoute::Managed(proxy.clone())),
    }
}

/// Registers `web_search` (when an API key is configured) and `web_fetch`.
pub fn install(registry: &mut ExtensionRegistryBuilder<Config>) {
    let extension = Arc::new(WebToolsExtension::default());
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.tool_contributor(extension);
}

#[cfg(test)]
mod tests {
    use codex_extension_api::ExtensionData;
    use codex_extension_api::ExtensionRegistryBuilder;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::credentials::SearchBackend;

    fn tool_names(config: WebToolsConfig, mode: WebSearchMode) -> Vec<String> {
        tool_names_with_proxy(config, mode, Some(StepNetworkProxy(None)))
    }

    fn tool_names_with_proxy(
        config: WebToolsConfig,
        mode: WebSearchMode,
        step_proxy: Option<StepNetworkProxy>,
    ) -> Vec<String> {
        let mut builder = ExtensionRegistryBuilder::<Config>::new();
        install(&mut builder);
        let registry = builder.build();
        let session_store = ExtensionData::new("session");
        let thread_store = ExtensionData::new("11111111-1111-4111-8111-111111111111");
        let step_store = ExtensionData::new("step");
        thread_store.insert(config);
        step_store.insert(mode);
        if let Some(step_proxy) = step_proxy {
            step_store.insert(step_proxy);
        }
        registry
            .tool_contributors()
            .iter()
            .flat_map(|contributor| {
                contributor.tools_for_step(&session_store, &thread_store, &step_store)
            })
            .map(|tool| tool.tool_name().to_string())
            .collect()
    }

    #[test]
    fn contributes_tools_depending_on_key_and_settings() {
        let home = tempfile::tempdir().unwrap();
        let config = WebToolsConfig {
            enabled: true,
            network_policy_configured: false,
            codex_home: home.path().to_path_buf(),
        };
        // Without a key only web_fetch is offered (unless BRAVE/KAGI_API_KEY is set).
        if std::env::var_os("BRAVE_API_KEY").is_none() && std::env::var_os("KAGI_API_KEY").is_none()
        {
            assert_eq!(
                tool_names(config.clone(), WebSearchMode::Cached),
                vec!["web_fetch"]
            );
        }
        credentials::save_api_key(home.path(), SearchBackend::Brave, "key").unwrap();
        assert_eq!(
            tool_names(config.clone(), WebSearchMode::Live),
            vec!["web_search", "web_fetch"]
        );
        assert!(tool_names(config.clone(), WebSearchMode::Disabled).is_empty());
        assert!(
            tool_names(
                WebToolsConfig {
                    enabled: false,
                    ..config
                },
                WebSearchMode::Live
            )
            .is_empty()
        );
    }

    #[test]
    fn web_fetch_needs_a_known_proxy_when_a_network_policy_is_configured() {
        let home = tempfile::tempdir().unwrap();
        let config = WebToolsConfig {
            enabled: true,
            network_policy_configured: false,
            codex_home: home.path().to_path_buf(),
        };
        let fetch_offered = |config: WebToolsConfig, step_proxy| {
            tool_names_with_proxy(config, WebSearchMode::Live, step_proxy)
                .contains(&"web_fetch".to_string())
        };
        // Without a network policy, a host that does not report its proxy is fine.
        assert!(fetch_offered(config.clone(), None));
        let with_policy = WebToolsConfig {
            network_policy_configured: true,
            ..config
        };
        // With one, web_fetch is only offered when the step's proxy is known.
        assert!(!fetch_offered(with_policy.clone(), None));
        assert!(fetch_offered(with_policy, Some(StepNetworkProxy(None))));
    }
}
