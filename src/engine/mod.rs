//! Container engine layer: builds and runs every `podman` invocation.
//!
//! Argument construction lives in pure functions so the exact command lines
//! can be unit-tested; [`PodmanBackend`] wires them to real processes. The
//! process runners, environment, and X11 socket directory are injectable so
//! tests can observe generated commands without a container runtime.

mod commands;
mod desktop;
mod podman;
#[cfg(test)]
mod tests;

pub use commands::*;
pub use desktop::X11_SOCKET_DIR;
pub use podman::PodmanBackend;
pub(crate) use podman::check_managed_name;

use crate::config::{DesktopSession, Network, Profile, Resources, StringMap};
use crate::process::{self, Output, RunOptions};
use anyhow::{Result, bail, ensure};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub const LABEL_MANAGED: &str = "io.zaribox.managed";
pub const LABEL_HOME: &str = "io.zaribox.home";
pub const LABEL_PROFILE: &str = "io.zaribox.security-profile";
pub const LABEL_PROJECT: &str = "io.zaribox.project-id";
pub(crate) const LABEL_AGENT_START_POLICY: &str = "io.zaribox.agent-start-policy";
pub(crate) const AGENT_START_POLICY: &str = "keep-id-user-env-v1";
pub(crate) const LABEL_DESKTOP_SESSION: &str = "io.zaribox.desktop-session";
const RESERVED_LABELS: &[&str] = &[
    LABEL_MANAGED,
    LABEL_HOME,
    LABEL_PROFILE,
    LABEL_AGENT_START_POLICY,
    LABEL_DESKTOP_SESSION,
];

pub trait Env {
    fn var(&self, key: &str) -> Option<String>;

    fn var_nonempty(&self, key: &str) -> Option<String> {
        self.var(key).filter(|value| !value.trim().is_empty())
    }
}

/// The real process environment.
pub struct SystemEnv;

impl Env for SystemEnv {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// Fixed environments for tests.
#[cfg(test)]
impl Env for HashMap<String, String> {
    fn var(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

fn s(value: impl Into<String>) -> String {
    value.into()
}

fn user_runtime_env(env: &StringMap) -> StringMap {
    // Manifest defaults must not replace the mirrored user's identity.
    env.iter()
        .filter(|(key, _)| !matches!(key.as_str(), "HOME" | "USER" | "LOGNAME"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct MountSpec {
    pub source: PathBuf,
    pub target: String,
    pub options: String,
}

/// Structured `podman create` options.
#[derive(Clone, Debug, PartialEq)]
pub struct CreatePolicy {
    pub profile: Profile,
    pub desktop_session: DesktopSession,
    pub network: Network,
    pub mounts: Vec<MountSpec>,
    pub workdir: Option<String>,
    pub resources: Resources,
    pub read_only_root: bool,
    pub writable_tmpfs: Vec<String>,
    pub labels: StringMap,
    pub extra_flags: Vec<String>,
    pub timeout: Option<Duration>,
}

impl Default for CreatePolicy {
    fn default() -> Self {
        Self {
            profile: Profile::Default,
            desktop_session: DesktopSession::default(),
            network: Network::Host,
            mounts: Vec::new(),
            workdir: None,
            resources: Resources::default(),
            read_only_root: false,
            writable_tmpfs: Vec::new(),
            labels: StringMap::new(),
            extra_flags: Vec::new(),
            timeout: None,
        }
    }
}

impl CreatePolicy {
    pub fn is_agent(&self) -> bool {
        self.profile == Profile::Agent
    }

    /// Protect the managed create transaction from option overrides.
    pub fn validate(&self) -> Result<()> {
        if let Some(flag) = self.extra_flags.iter().find(|flag| {
            let option = flag.split('=').next().unwrap_or_default();
            matches!(option, "--name" | "--replace" | "--cidfile")
        }) {
            bail!("ExtraFlags cannot override managed create option: {flag}");
        }
        if self.is_agent() {
            ensure!(
                self.desktop_session == DesktopSession::default(),
                "desktop integration is not allowed in agent mode"
            );
            ensure!(
                self.extra_flags.is_empty(),
                "extra flags are not allowed with the agent security profile"
            );
            ensure!(
                self.network != Network::Host,
                "host networking is not allowed in agent mode"
            );
        }
        if let Some(label) = self
            .labels
            .keys()
            .find(|k| RESERVED_LABELS.contains(&k.as_str()))
        {
            bail!("reserved container label: {label}");
        }
        Ok(())
    }
}

/// Host facts that feed into `podman create`.
pub struct CreateHost<'a> {
    pub user: &'a HostUser,
    pub host_home: &'a str,
    pub rootless: bool,
    pub env: &'a dyn Env,
}

/// Everything `podman create` needs besides the host.
pub struct CreateRequest<'a> {
    pub name: &'a str,
    pub image: &'a str,
    pub home_dir: &'a str,
    pub home_mount: bool,
    pub policy: &'a CreatePolicy,
}

#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// Run as the mirrored host user instead of root.
    pub as_user: bool,
    /// Fail on a non-zero exit status.
    pub check: bool,
    /// Execute without starting or provisioning the container.
    pub running_only: bool,
    pub timeout: Option<Duration>,
    pub max_output: Option<usize>,
    /// Known profile; looked up from container labels when `None`.
    pub agent: Option<bool>,
    pub workdir: Option<String>,
    pub env: Option<StringMap>,
    /// Manifest defaults, only passed to commands running as a non-root user.
    pub runtime_env: StringMap,
}

impl ExecOptions {
    pub(crate) fn effective_env(&self, host_uid: u32) -> Option<StringMap> {
        let mut env = if self.as_user && host_uid != 0 {
            user_runtime_env(&self.runtime_env)
        } else {
            StringMap::new()
        };
        if let Some(overrides) = &self.env {
            env.extend(overrides.clone());
        }
        (!env.is_empty()).then_some(env)
    }
}

/// A failed create can still have produced an independently verified runtime ID.
#[derive(Debug)]
pub struct CreateFailure {
    pub error: anyhow::Error,
    pub created_id: Option<String>,
}

impl From<anyhow::Error> for CreateFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            created_id: None,
        }
    }
}

/// Operations the service layer needs from a container runtime.
pub trait Backend {
    fn name(&self) -> &'static str {
        "podman"
    }
    fn runtime_present(&self) -> bool;
    /// Fail before reconciliation mutates any containers on an unsupported host.
    fn check_agent_host(&self) -> Result<()>;
    fn container_exists(&self, name: &str) -> Result<bool>;
    /// Resolve a container to its immutable runtime ID, not an image ID.
    fn container_id(&self, name: &str) -> Result<Option<String>>;
    /// Create without starting. Report only an ID known to be from this create,
    /// including when the runtime fails after producing that identity.
    fn create(&self, request: &CreateRequest<'_>) -> Result<String, CreateFailure>;
    fn initialize(&self, id: &str, request: &CreateRequest<'_>) -> Result<()>;
    fn exec(&self, name: &str, command: &[String], options: &ExecOptions) -> Result<Output>;
    /// Apply the same deadline to all subprocesses in this exec operation.
    fn with_exec_deadline(
        &self,
        deadline: process::Deadline,
        operation: &mut dyn FnMut() -> Result<Output>,
    ) -> Result<Output>;
    fn enter(&self, name: &str, runtime_env: &StringMap) -> Result<i32>;
    fn post_install(&self, name: &str, home_dir: &str) -> Result<()>;
    fn start(&self, name: &str) -> Result<()>;
    fn stop(&self, name: &str) -> Result<()>;
    fn remove(&self, name: &str) -> Result<()>;
    fn rename(&self, name: &str, new_name: &str) -> Result<()>;
    fn label(&self, name: &str, key: &str) -> Result<Option<String>>;
    fn agent_start_policy_current(&self, id: &str) -> Result<bool> {
        Ok(self.label(id, LABEL_AGENT_START_POLICY)?.as_deref() == Some(AGENT_START_POLICY))
    }
    fn desktop_session(&self, id: &str) -> Result<Option<DesktopSession>> {
        Ok(self
            .label(id, LABEL_DESKTOP_SESSION)?
            .as_deref()
            .and_then(DesktopSession::from_runtime_label))
    }
    fn image_digest(&self, name: &str) -> Result<Option<String>>;
    fn is_running(&self, name: &str) -> Result<bool>;
}

pub type Runner = dyn Fn(&[String], RunOptions) -> Result<Output>;
pub type InteractiveRunner = dyn Fn(&[String]) -> Result<i32>;
