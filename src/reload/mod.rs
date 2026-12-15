#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Credentials, Disclosure};
use crate::gateway::Gateway;
use crate::vault::{Fingerprint, Fingerprints, Vault, sha256};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub(crate) struct LoadedConfig {
    pub(crate) config: Config,
    pub(crate) hash: Fingerprint,
}

pub(crate) async fn load_initial(
    home: &Path,
    disclosure_override: Option<Disclosure>,
) -> Result<LoadedConfig> {
    let bytes = tokio::fs::read(home.join("config.toml"))
        .await
        .context("read config; run mcp-relay init first")?;
    let hash = sha256(&bytes);
    let mut config = Config::parse(&bytes)?;
    if let Some(mode) = disclosure_override {
        config.disclosure = mode;
    }

    Ok(LoadedConfig { config, hash })
}

pub(crate) struct ReloadSignal {
    #[cfg(unix)]
    sighup: Option<tokio::signal::unix::Signal>,
}

impl fmt::Debug for ReloadSignal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReloadSignal")
            .finish_non_exhaustive()
    }
}

impl ReloadSignal {
    pub(crate) fn register() -> Self {
        #[cfg(unix)]
        {
            let sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                .inspect_err(|error| tracing::warn!(error = %error, "failed to register SIGHUP"))
                .ok();
            Self { sighup }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        if let Some(signal) = self.sighup.as_mut()
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending().await
    }
}

#[derive(Debug, Default)]
struct Warnings {
    config: Option<String>,
    credentials: bool,
    unreadable: BTreeSet<String>,
    listen: Option<SocketAddr>,
    backend: Option<Credentials>,
}

impl Warnings {
    fn credentials_failed(&mut self) {
        if !self.credentials {
            tracing::warn!("skipping credential reload: failed to read credentials");
            self.credentials = true;
        }
    }

    fn credentials_ok(&mut self, unreadable: &BTreeSet<String>) {
        self.credentials = false;
        self.unreadable.retain(|name| unreadable.contains(name));
        for name in unreadable {
            if self.unreadable.insert(name.clone()) {
                tracing::warn!(
                    upstream = name,
                    "upstream credentials unreadable; check file permissions and integrity"
                );
            }
        }
    }
}

#[derive(Debug)]
struct ReloaderState {
    config: Config,
    config_hash: Fingerprint,
    fingerprints: Fingerprints,
    listen: SocketAddr,
    credentials: Credentials,
    warnings: Warnings,
}

#[derive(Debug)]
struct ReloaderInner {
    home: PathBuf,
    disclosure_override: Option<Disclosure>,
    vault: Vault,
    gateway: Gateway,
    state: Mutex<ReloaderState>,
}

#[derive(Debug, Clone)]
pub(crate) struct Reloader(Arc<ReloaderInner>);

impl Reloader {
    pub(crate) async fn new(
        home: PathBuf,
        loaded: LoadedConfig,
        disclosure_override: Option<Disclosure>,
        vault: Vault,
        gateway: Gateway,
    ) -> Self {
        let mut warnings = Warnings::default();
        let fingerprints = match vault.fingerprints(&enabled_names(&loaded.config)).await {
            Ok(fingerprints) => {
                warnings.credentials_ok(&fingerprints.unreadable);
                fingerprints
            }
            Err(_) => {
                warnings.credentials_failed();
                Fingerprints::default()
            }
        };
        let listen = loaded.config.listen;
        let credentials = loaded.config.credentials;

        Self(Arc::new(ReloaderInner {
            home,
            disclosure_override,
            vault,
            gateway,
            state: Mutex::new(ReloaderState {
                config: loaded.config,
                config_hash: loaded.hash,
                fingerprints,
                listen,
                credentials,
                warnings,
            }),
        }))
    }

    pub(crate) async fn sync(&self) {
        let mut state = self.0.state.lock().await;
        let next_config = self.read_config(&mut state).await;
        let effective = next_config.as_ref().map_or(&state.config, |(cfg, _)| cfg);
        let names = enabled_names(effective);

        let invalidated = match self.0.vault.fingerprints(&names).await {
            Ok(next_fingerprints) => {
                state.warnings.credentials_ok(&next_fingerprints.unreadable);
                let invalidated = names
                    .iter()
                    .filter(|name| {
                        state
                            .fingerprints
                            .invalidated(&next_fingerprints, name, &self.0.vault)
                    })
                    .cloned()
                    .collect();
                state.fingerprints = next_fingerprints;
                invalidated
            }
            Err(_) => {
                state.warnings.credentials_failed();
                BTreeSet::new()
            }
        };

        let config_changed = next_config.is_some();
        if let Some((config, hash)) = next_config {
            state.config = config;
            state.config_hash = hash;
        }

        if config_changed || !invalidated.is_empty() {
            self.0.gateway.reconcile(&state.config, &invalidated);
            tracing::info!(
                config_changed,
                invalidated_upstreams = invalidated.len(),
                "reloaded relay configuration"
            );
        }
    }

    pub(crate) async fn watch(self, stop: CancellationToken, mut signal: ReloadSignal) {
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        poll.tick().await;

        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = poll.tick() => self.sync().await,
                () = signal.recv() => {
                    tracing::info!("received SIGHUP; syncing configuration");
                    self.sync().await;
                }
            }
        }
    }

    async fn read_config(&self, state: &mut ReloaderState) -> Option<(Config, Fingerprint)> {
        let bytes = match tokio::fs::read(self.0.home.join("config.toml")).await {
            Ok(bytes) => bytes,
            Err(error) => {
                warn_once(
                    &mut state.warnings.config,
                    &error.to_string(),
                    "skipping reload: failed to read config.toml",
                );
                return None;
            }
        };

        let hash = sha256(&bytes);
        if hash == state.config_hash {
            state.warnings.config = None;
            return None;
        }

        let mut parsed = match Config::parse(&bytes) {
            Ok(config) => config,
            Err(error) => {
                warn_once(
                    &mut state.warnings.config,
                    &format!("{error:#}"),
                    "skipping reload: invalid config.toml",
                );
                return None;
            }
        };

        state.warnings.config = None;
        warn_restart_required(
            &mut state.warnings.listen,
            state.listen,
            parsed.listen,
            "listen address change requires restart; keeping active listener",
        );
        warn_restart_required(
            &mut state.warnings.backend,
            state.credentials,
            parsed.credentials,
            "credentials backend change requires restart; keeping active credential store",
        );

        if let Some(mode) = self.0.disclosure_override {
            parsed.disclosure = mode;
        }

        Some((parsed, hash))
    }
}

fn warn_once(slot: &mut Option<String>, message: &str, context: &'static str) {
    if slot.as_deref() != Some(message) {
        tracing::warn!(error = %message, "{context}");
        *slot = Some(message.to_owned());
    }
}

fn warn_restart_required<T: Copy + Eq + fmt::Debug>(
    slot: &mut Option<T>,
    active: T,
    configured: T,
    message: &'static str,
) {
    if configured == active {
        *slot = None;
    } else if *slot != Some(configured) {
        tracing::warn!(?active, ?configured, "{message}");
        *slot = Some(configured);
    }
}

fn enabled_names(config: &Config) -> BTreeSet<String> {
    config
        .upstreams
        .iter()
        .filter(|(_, upstream)| upstream.is_enabled())
        .map(|(name, _)| name.clone())
        .collect()
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<Reloader>();
    assert_send_sync::<ReloadSignal>();
    let _ = |reloader: Reloader, stop: CancellationToken, signal: ReloadSignal| {
        assert_future_send(reloader.sync());
        assert_future_send(reloader.watch(stop, signal));
    };
};
