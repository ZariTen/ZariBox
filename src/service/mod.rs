//! Orchestration shared by the CLI and the MCP server: validation, planning,
//! reconciliation, execution, and removal of managed boxes.

mod operations;
mod plan;
mod reconcile;
#[cfg(test)]
pub(crate) mod tests;

use crate::config::{self, Manifest, Profile, StringMap};
use crate::engine::{
    Backend, CreatePolicy, LABEL_MANAGED, LABEL_PROFILE, LABEL_PROJECT, MountSpec, PodmanBackend,
    check_managed_name,
};
use crate::paths;
use crate::state::{self, ProjectLock, ProjectRecord, ProjectStore};
use anyhow::{Context, Result, bail, ensure};
use schemars::JsonSchema;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const READ_ONLY_TMPFS: &str = "/tmp:rw,nosuid,nodev,size=256m";

#[derive(Debug, Serialize, JsonSchema)]
pub struct Validation {
    pub valid: bool,
    pub config_path: PathBuf,
    pub name: String,
    pub image: String,
    pub kind: &'static str,
    pub security_profile: Profile,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", content = "details", rename_all = "snake_case")]
pub enum Action {
    Create { image: String },
    Recreate { from: Option<String>, to: String },
    InstallPackages { packages: Vec<String> },
    RemovePackages { packages: Vec<String> },
    RunPostInstall { count: usize },
}

impl Action {
    pub fn destructive(&self) -> bool {
        matches!(self, Self::Recreate { .. } | Self::RemovePackages { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct PlannedAction {
    #[serde(flatten)]
    pub action: Action,
    pub destructive: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Plan {
    pub project_id: String,
    pub container: String,
    pub config_path: PathBuf,
    pub actions: Vec<PlannedAction>,
    pub requires_force: bool,
    pub identity_digest: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub legacy_baseline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<Rebuild>,
}

/// The plan and the runtime snapshot it was computed against.
struct Reconciliation {
    existing: Option<String>,
    record: Option<ProjectRecord>,
    plan: Plan,
    needs_create: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Rebuild {
    pub reason: RebuildReason,
    pub changed_fields: Vec<String>,
    pub field_diff_scope: &'static str,
    pub preserves: RebuildPreservation,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebuildReason {
    ConfigChanged,
    LegacyIdentityChanged,
    NoAppliedRecord,
    RuntimeIdentityChanged,
    AgentStartupPolicyOutdated,
    DesktopSessionPolicyOutdated,
    FingerprintBaselineUnavailable,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RebuildPreservation {
    pub home: bool,
    pub bind_mount_sources: bool,
    pub container_writable_layer: bool,
}

fn applied_baseline<'a>(
    record: Option<&'a ProjectRecord>,
    name: &str,
    runtime_id: Option<&str>,
) -> Option<&'a ProjectRecord> {
    let runtime_id = runtime_id?;
    record.filter(|record| {
        record.container_name == name
            && match record.applied_runtime_id.as_deref() {
                Some(applied) => applied == runtime_id,
                // Keep pre-ID reconciliation by name, but do not backfill an ID.
                None => record.applied_fields.is_none(),
            }
    })
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Status {
    pub project_id: String,
    pub container: String,
    pub config_path: PathBuf,
    pub exists: bool,
    pub config_in_sync: bool,
    pub runtime_state: RuntimeState,
    pub config_state: SyncState,
    pub package_state: SyncState,
    pub desired_packages: Vec<String>,
    pub applied_packages: Vec<String>,
    pub install: Vec<String>,
    pub remove: Vec<String>,
    pub desired_image: String,
    pub live_image_digest: Option<String>,
    pub security_profile: Profile,
    pub expires_at: Option<f64>,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeState {
    Missing,
    Stopped,
    Running,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    NotApplicable,
    Unknown,
    InSync,
    Drifted,
    LegacyMatch,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Operation {
    pub operation_id: String,
    pub changed: bool,
    pub container: String,
    pub actions: Vec<&'static str>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ExecResult {
    pub container: String,
    pub argv: Vec<String>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BoxSummary {
    pub project_id: String,
    pub name: String,
    pub config_path: PathBuf,
    pub exists: bool,
    pub running: bool,
    pub image: String,
    pub image_digest: Option<String>,
    pub security_profile: Profile,
    pub expires_at: Option<f64>,
}

impl BoxSummary {
    fn from_record(record: ProjectRecord, exists: bool, running: bool) -> Self {
        Self {
            running,
            exists,
            project_id: record.project_id,
            name: record.container_name,
            config_path: record.config_path,
            image: record.image,
            image_digest: record.image_digest,
            security_profile: record.security_profile,
            expires_at: record.expires_at,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CleanupReport {
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct EnsureOptions {
    /// Allow destructive actions (recreation, package removal).
    pub force: bool,
    /// Rebuild even when the container is in sync (implies `force`).
    pub recreate: bool,
    pub lock_timeout: Duration,
}

impl Default for EnsureOptions {
    fn default() -> Self {
        Self {
            force: false,
            recreate: false,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub timeout: Duration,
    pub max_output: usize,
    pub as_root: bool,
    pub workdir: Option<String>,
    pub env: StringMap,
}

impl ExecRequest {
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            timeout: Duration::from_secs(300),
            max_output: 1024 * 1024,
            as_root: false,
            workdir: None,
            env: StringMap::new(),
        }
    }
}

fn default_home(name: &str) -> PathBuf {
    paths::env_nonempty("XDG_DATA_HOME")
        .map(|dir| paths::expand(&dir))
        .unwrap_or_else(|| paths::home_dir().join(".local/share"))
        .join("zaribox/home")
        .join(name)
}

fn home_for(manifest: &Manifest) -> PathBuf {
    manifest
        .home_dir
        .clone()
        .unwrap_or_else(|| default_home(&manifest.name))
}

/// Mount roots an AgentBox may reach: `$ZARIBOX_ALLOWED_MOUNT_ROOTS` or the
/// manifest directory.
fn allowed_roots(manifest: &Manifest) -> Vec<PathBuf> {
    let configured: Vec<PathBuf> = std::env::var_os("ZARIBOX_ALLOWED_MOUNT_ROOTS")
        .map(|raw| {
            std::env::split_paths(&raw)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| paths::canonical(paths::expand(&p.to_string_lossy())))
                .collect()
        })
        .unwrap_or_default();
    if configured.is_empty() {
        vec![project_dir(manifest)]
    } else {
        configured
    }
}

fn project_dir(manifest: &Manifest) -> PathBuf {
    let path = &manifest.path;
    path.parent().unwrap_or(path).to_path_buf()
}

fn check_agent_home(manifest: &Manifest) -> Result<()> {
    let Some(home) = manifest.home_dir.as_deref() else {
        return Ok(());
    };
    ensure!(
        !home.is_symlink(),
        "agent HomeDir must not be a symbolic link"
    );
    let resolved = paths::canonical(home);
    ensure!(
        resolved != paths::canonical(paths::home_dir()),
        "agent HomeDir cannot be the host home directory"
    );
    ensure!(
        allowed_roots(manifest)
            .iter()
            .any(|root| resolved.starts_with(root)),
        "agent HomeDir is outside the allowed roots: {}",
        resolved.display()
    );
    Ok(())
}

fn mount_specs(manifest: &Manifest) -> Result<Vec<MountSpec>> {
    let agent = manifest.profile() == Profile::Agent;
    let base = project_dir(manifest);
    let roots = allowed_roots(manifest);
    manifest
        .mounts
        .iter()
        .map(|mount| {
            let source = paths::expand(&mount.source);
            let source = paths::canonical(base.join(source));
            ensure!(
                source.exists(),
                "mount source does not exist: {}",
                source.display()
            );
            ensure!(
                !agent || roots.iter().any(|root| source.starts_with(root)),
                "agent mount is outside the allowed roots: {}",
                source.display()
            );
            let mut options = vec![if mount.read_only { "ro" } else { "rw" }];
            for option in &mount.options {
                if !options.contains(&option.as_str()) {
                    options.push(option);
                }
            }
            Ok(MountSpec {
                source,
                target: mount.target.clone(),
                options: options.join(","),
            })
        })
        .collect()
}

/// Host-side checks that depend on the filesystem.
fn check_host(manifest: &Manifest) -> Result<()> {
    check_managed_name(&manifest.name)?;
    if manifest.profile() == Profile::Agent {
        check_agent_home(manifest)?;
    }
    mount_specs(manifest).map(drop)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Cli,
    AgentOnly,
}

pub struct Service {
    backend: Box<dyn Backend>,
    runtime_lock_root: PathBuf,
}

impl Default for Service {
    fn default() -> Self {
        Self::new(Box::new(PodmanBackend::new()))
    }
}

impl Service {
    pub fn new(backend: Box<dyn Backend>) -> Self {
        Self {
            backend,
            runtime_lock_root: state::runtime_lock_root(),
        }
    }

    pub fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    /// Resolve a manifest path, container name, or (with `None`) the manifest
    /// in the current directory, then load and validate it.
    pub fn load(&self, target: Option<&str>) -> Result<Manifest> {
        let path = match target {
            Some(target) if !target.is_empty() => {
                let found = config::find_manifest(Some(target));
                let looks_like_path =
                    target.contains('/') || target.ends_with(".yaml") || target.ends_with(".yml");
                if looks_like_path {
                    // Clearly a path: don't fall back to container-name lookup.
                    found?
                } else {
                    found.or_else(|_| manifest_for_container(target))?
                }
            }
            _ => config::find_manifest(None)?,
        };
        let mut manifest = config::load(&path)?;
        manifest.path = paths::canonical(&path);
        check_host(&manifest)?;
        Ok(manifest)
    }

    pub(crate) fn check_agent_manifest(manifest: &Manifest) -> Result<()> {
        ensure!(
            manifest.is_agent_box(),
            "MCP tools only operate on versioned AgentBox manifests"
        );
        check_host(manifest)
    }

    pub fn validate(&self, target: Option<&str>) -> Result<Validation> {
        Ok(Self::validate_loaded(&self.load(target)?))
    }

    pub(crate) fn validate_loaded(manifest: &Manifest) -> Validation {
        Validation {
            valid: true,
            config_path: manifest.path.clone(),
            name: manifest.name.clone(),
            image: manifest.image.clone(),
            kind: if manifest.is_agent_box() {
                "AgentBox"
            } else {
                "DesktopBox"
            },
            security_profile: manifest.profile(),
        }
    }

    fn check_owner(&self, id: &str, name: &str, project_id: &str) -> Result<Option<String>> {
        ensure!(
            self.backend.label(id, LABEL_MANAGED)?.as_deref() == Some("true"),
            "refusing to mutate unmanaged container '{name}'"
        );
        let owner = self.backend.label(id, LABEL_PROJECT)?;
        if owner.as_deref().is_some_and(|owner| owner != project_id) {
            bail!("container '{name}' belongs to another ZariBox project");
        }
        Ok(owner)
    }

    fn command_target(&self, manifest: &Manifest, project_id: &str) -> Result<String> {
        let id = self.owned_command_target(manifest, project_id)?;
        self.check_desktop_command_policy(manifest, &id, false)?;
        Ok(id)
    }

    fn owned_command_target(&self, manifest: &Manifest, project_id: &str) -> Result<String> {
        let name = &manifest.name;
        let id = self.backend.container_id(name)?.with_context(|| {
            format!("container '{name}' does not exist; run 'zaribox create' first")
        })?;
        let owner = self.check_owner(&id, name, project_id)?;
        ensure!(
            owner.is_some() || manifest.profile() != Profile::Agent,
            "agent container '{name}' has no project ownership label; recreate it"
        );
        let profile = self.backend.label(&id, LABEL_PROFILE)?;
        ensure!(
            profile.as_deref() == Some(manifest.profile().as_str())
                || (profile.is_none() && manifest.profile() == Profile::Default),
            "container '{name}' runtime security profile does not match the manifest; recreate it"
        );
        Ok(id)
    }

    /// Returns true only for the running-only legacy export path.
    fn check_desktop_command_policy(
        &self,
        manifest: &Manifest,
        id: &str,
        exporting: bool,
    ) -> Result<bool> {
        if manifest.profile() != Profile::Default {
            return Ok(false);
        }
        let name = &manifest.name;
        match self.backend.desktop_session(id)? {
            Some(applied) => ensure!(
                applied == manifest.desktop_session,
                "DevBox '{name}' graphics/audio policy differs from the manifest; rebuild with 'zaribox create --recreate'"
            ),
            None if exporting => {
                ensure!(
                    self.backend.is_running(id)?,
                    "legacy DevBox '{name}' is stopped; this release will not start it. Use the previous release's 'zaribox export' in a trusted session before recreating if you need its package list"
                );
                return Ok(true);
            }
            None => bail!(
                "DevBox '{name}' session policy is outdated; rebuild with 'zaribox create --recreate'"
            ),
        }
        Ok(false)
    }

    fn matches_agent_id(&self, id: &str, project_id: &str) -> Result<bool> {
        Ok(
            self.backend.label(id, LABEL_MANAGED)?.as_deref() == Some("true")
                && self.backend.label(id, LABEL_PROJECT)?.as_deref() == Some(project_id)
                && self.backend.label(id, LABEL_PROFILE)?.as_deref()
                    == Some(Profile::Agent.as_str()),
        )
    }

    fn verify_agent_id(&self, id: &str, name: &str, project_id: &str) -> Result<()> {
        ensure!(
            self.matches_agent_id(id, project_id)?,
            "container '{name}' does not have the required ZariBox ownership and agent profile"
        );
        Ok(())
    }

    fn verify_owned_id(&self, id: &str, name: &str, project_id: &str) -> Result<()> {
        let owner = self.check_owner(id, name, project_id)?;
        ensure!(
            owner.is_some(),
            "container '{name}' has no project ownership label"
        );
        Ok(())
    }

    /// All callers lock in project → runtime name order. The timeout covers both locks.
    fn mutation_locks(
        &self,
        store: &ProjectStore,
        name: &str,
        timeout: Duration,
    ) -> Result<(ProjectLock, ProjectLock)> {
        let start = Instant::now();
        let project = store.lock(timeout)?;
        let remaining = timeout.saturating_sub(start.elapsed());
        ensure!(
            timeout.is_zero() || !remaining.is_zero(),
            "timed out before acquiring the runtime name lock"
        );
        let runtime = state::lock_runtime_name(&self.runtime_lock_root, name, remaining)?;
        Ok((project, runtime))
    }

    fn verify_access(&self, id: &str, name: &str, project_id: &str, access: Access) -> Result<()> {
        match access {
            Access::Cli => self.verify_owned_id(id, name, project_id),
            Access::AgentOnly => self.verify_agent_id(id, name, project_id),
        }
    }
}

/// Manifest recorded for a managed container name.
fn manifest_for_container(name: &str) -> Result<PathBuf> {
    state::all_records()
        .into_iter()
        .find(|r| r.container_name == name && r.config_path.is_file())
        .map(|r| r.config_path)
        .with_context(|| format!("no manifest or managed container named '{name}'"))
}
