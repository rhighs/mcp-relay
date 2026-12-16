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

#[path = "acceptance/hot_reload.rs"]
mod hot_reload;

#[path = "acceptance/http_compat.rs"]
mod http_compat;

#[path = "acceptance/legacy_elicitation.rs"]
mod legacy_elicitation;

#[path = "acceptance/legacy_surface.rs"]
mod legacy_surface;

#[path = "acceptance/lifecycle.rs"]
mod lifecycle;

#[path = "acceptance/no_vault.rs"]
mod no_vault;

#[path = "acceptance/oauth.rs"]
mod oauth;

#[path = "acceptance/oauth_confidential.rs"]
mod oauth_confidential;

#[path = "acceptance/profile_reload.rs"]
mod profile_reload;

#[path = "acceptance/profiles.rs"]
mod profiles;

#[path = "acceptance/profiles_cli.rs"]
mod profiles_cli;

#[path = "acceptance/profiles_routing.rs"]
mod profiles_routing;

#[path = "acceptance/progressive.rs"]
mod progressive;

#[path = "acceptance/protocol.rs"]
mod protocol;

#[path = "acceptance/run/mod.rs"]
mod run;

#[cfg(unix)]
#[path = "acceptance/service.rs"]
mod service;

#[cfg(windows)]
#[path = "acceptance/service_windows.rs"]
mod service;

#[path = "acceptance/stdio.rs"]
mod stdio;
