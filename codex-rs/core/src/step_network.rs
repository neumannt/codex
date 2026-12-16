//! The managed network proxy of a sampling step, for harness-side tools.

use codex_network_proxy::NetworkProxy;

/// The managed network proxy that sandboxed commands of this step use, or `None` when
/// sandboxed commands reach the network directly.
///
/// Core inserts this into every step's extension data, so that tools running in the
/// harness (outside the sandbox) can send their requests through the same proxy and are
/// subject to the same network policy. A step store without this value comes from a host
/// that does not report its proxy; such tools should then refuse network access when a
/// network policy is configured.
#[derive(Clone, Debug)]
pub struct StepNetworkProxy(pub Option<NetworkProxy>);
