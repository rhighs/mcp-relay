mod support;

#[path = "acceptance/aggregation.rs"]
mod aggregation;

#[path = "acceptance/cache.rs"]
mod cache;

#[path = "acceptance/capabilities.rs"]
mod capabilities;

#[path = "acceptance/credentials.rs"]
mod credentials;

#[path = "acceptance/gateway_catalogue.rs"]
mod gateway_catalogue;

#[path = "acceptance/gateway_errors.rs"]
mod gateway_errors;

#[path = "acceptance/legacy_elicitation.rs"]
mod legacy_elicitation;

#[path = "acceptance/legacy_surface.rs"]
mod legacy_surface;

#[path = "acceptance/lifecycle.rs"]
mod lifecycle;

#[path = "acceptance/oauth.rs"]
mod oauth;

#[path = "acceptance/protocol.rs"]
mod protocol;

#[path = "acceptance/run.rs"]
mod run;

#[path = "acceptance/run_edges.rs"]
mod run_edges;

#[cfg(unix)]
#[path = "acceptance/service.rs"]
mod service;

#[cfg(windows)]
#[path = "acceptance/service_windows.rs"]
mod service;
