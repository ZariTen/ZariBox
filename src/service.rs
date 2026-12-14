//! Orchestration shared by the CLI and the MCP server: validation, planning,
//! reconciliation, execution, and removal of managed boxes.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use schemars::JsonSchema;
use serde::Serialize;

use crate::config::{self, Manifest, Profile, StringMap};
use crate::engine::{
    Backend, CreatePolicy, CreateRequest, ExecOptions, LABEL_MANAGED, LABEL_PROFILE, LABEL_PROJECT,
    MountSpec, PodmanBackend, check_managed_name,
};
use crate::logging;
use crate::paths;
use crate::pkgmgr::{self, PackageManager};
use crate::process::{Deadline, DeadlineExceeded, Output, TIMEOUT_EXIT_CODE};
use crate::state::{self, IdentityFields, ProjectLock, ProjectRecord, ProjectStore};

pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const PROVISION_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const DEFAULT_PROVISION_TIMEOUT: Duration = Duration::from_secs(900);
const READ_ONLY_TMPFS: &str = "/tmp:rw,nosuid,nodev,size=256m";

// ---------------------------------------------------------------------------
// Results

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

fn rebuild_reason(
    manifest: &Manifest,
    store: &ProjectStore,
    record: &ProjectRecord,
    id: &str,
) -> Result<Option<(RebuildReason, Vec<String>)>> {
    let Some(applied) = &record.applied_fields else {
        return Ok(
            (record.applied_identity_digest != state::identity_digest(manifest))
                .then_some((RebuildReason::LegacyIdentityChanged, Vec::new())),
        );
    };
    let unavailable = || Some((RebuildReason::FingerprintBaselineUnavailable, Vec::new()));
    let Some(key) = store.identity_key()? else {
        return Ok(unavailable());
    };
    let desired = IdentityFields::new(
        manifest,
        &home_for(manifest),
        &mount_specs(manifest)?,
        &key,
        id,
    );
    let Some(changed) = desired.changed_since(applied) else {
        return Ok(unavailable());
    };
    Ok((!changed.is_empty()).then_some((RebuildReason::ConfigChanged, changed)))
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

// ---------------------------------------------------------------------------
// Helpers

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

fn provision_timeout() -> Result<Duration> {
    let Some(raw) = paths::env_nonempty("ZARIBOX_PROVISION_TIMEOUT") else {
        return Ok(DEFAULT_PROVISION_TIMEOUT);
    };
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|secs| *secs > 0.0)
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .context("ZARIBOX_PROVISION_TIMEOUT must be a positive number of seconds")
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

fn create_policy(manifest: &Manifest, project_id: &str) -> Result<CreatePolicy> {
    let read_only = manifest.security.read_only_root_filesystem;
    let mut labels = StringMap::from([(LABEL_PROJECT.to_string(), project_id.to_string())]);
    labels.extend(
        manifest
            .labels
            .iter()
            .map(|(key, value)| (format!("io.zaribox.user-label.{key}"), value.clone())),
    );
    Ok(CreatePolicy {
        profile: manifest.profile(),
        desktop_session: manifest.desktop_session,
        network: manifest.network(),
        mounts: mount_specs(manifest)?,
        workdir: manifest.workdir.clone(),
        resources: state::effective_resources(manifest),
        read_only_root: read_only,
        writable_tmpfs: if read_only {
            vec![READ_ONLY_TMPFS.to_string()]
        } else {
            Vec::new()
        },
        labels,
        extra_flags: manifest.extra_flags.clone(),
        timeout: Some(provision_timeout()?),
    })
}

/// Rewrite the top-level `Packages:` block of a flat manifest.
fn write_packages(manifest: &Manifest, merged: &[String]) -> Result<()> {
    ensure!(
        !manifest.is_agent_box(),
        "export only edits desktop manifests; add packages to Runtime.Packages manually"
    );
    let block: String = std::iter::once("Packages:\n".to_string())
        .chain(merged.iter().map(|p| format!("  - {p}\n")))
        .collect();

    let text = std::fs::read_to_string(&manifest.path)
        .with_context(|| format!("cannot read {}", manifest.path.display()))?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let updated = match lines.iter().position(|l| l.starts_with("Packages:")) {
        Some(start) => {
            // The block ends at the next non-indented, non-blank line.
            let end = lines[start + 1..]
                .iter()
                .position(|l| !l.trim().is_empty() && !l.starts_with([' ', '\t', '-']))
                .map_or(lines.len(), |offset| start + 1 + offset);
            [lines[..start].concat(), block, lines[end..].concat()].concat()
        }
        None => format!("{}\n{block}", text.trim_end_matches('\n')),
    };
    state::atomic_write(&manifest.path, &updated)
}

// ---------------------------------------------------------------------------
// Service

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

    pub fn plan(&self, target: Option<&str>) -> Result<Plan> {
        self.plan_loaded(&self.load(target)?, Access::Cli)
    }

    pub(crate) fn plan_loaded(&self, manifest: &Manifest, access: Access) -> Result<Plan> {
        self.inspect(manifest, access, |store, id| {
            Ok(self.plan_manifest(manifest, &store, id, false)?.plan)
        })
    }

    /// Keep the scoped read locks until every runtime probe has finished.
    fn inspect<T>(
        &self,
        manifest: &Manifest,
        access: Access,
        inspect: impl FnOnce(ProjectStore, Option<String>) -> Result<T>,
    ) -> Result<T> {
        let store = ProjectStore::for_canonical_path(&manifest.path);
        let name = &manifest.name;
        let _locks = if access == Access::AgentOnly {
            Some(self.mutation_locks(&store, name, DEFAULT_LOCK_TIMEOUT)?)
        } else {
            None
        };
        let id = self.backend.container_id(name)?;
        if access == Access::AgentOnly
            && let Some(id) = &id
        {
            self.verify_agent_id(id, name, &store.project_id)?;
        }
        inspect(store, id)
    }

    fn runtime_policy_drift(
        &self,
        manifest: &Manifest,
        id: &str,
    ) -> Result<Option<(RebuildReason, Vec<String>)>> {
        let agent =
            self.backend.label(id, LABEL_PROFILE)?.as_deref() == Some(Profile::Agent.as_str());
        if manifest.profile() == Profile::Agent
            && agent
            && !self.backend.agent_start_policy_current(id)?
        {
            return Ok(Some((
                RebuildReason::AgentStartupPolicyOutdated,
                Vec::new(),
            )));
        }
        if manifest.profile() == Profile::Default
            && !agent
            && self.backend.desktop_session(id)?.is_none()
        {
            return Ok(Some((
                RebuildReason::DesktopSessionPolicyOutdated,
                Vec::new(),
            )));
        }
        Ok(None)
    }

    fn plan_manifest(
        &self,
        manifest: &Manifest,
        store: &ProjectStore,
        existing: Option<String>,
        recreate: bool,
    ) -> Result<Reconciliation> {
        let id = existing.as_deref();
        let record = store.load()?;
        let baseline = applied_baseline(record.as_ref(), &manifest.name, id);
        let legacy_baseline = baseline.is_some_and(|r| r.applied_fields.is_none());
        let rebuild = if let Some(id) = id {
            let reason = if baseline.is_none() && record.is_some() {
                Some((RebuildReason::RuntimeIdentityChanged, Vec::new()))
            } else if let Some(drift) = self.runtime_policy_drift(manifest, id)? {
                Some(drift)
            } else if let Some(baseline) = baseline {
                rebuild_reason(manifest, store, baseline, id)?
            } else {
                Some((RebuildReason::NoAppliedRecord, Vec::new()))
            };
            reason.map(|(reason, changed_fields)| Rebuild {
                reason,
                changed_fields,
                field_diff_scope: "manifest_and_resolved_paths",
                preserves: RebuildPreservation {
                    home: true,
                    bind_mount_sources: true,
                    container_writable_layer: false,
                },
            })
        } else {
            None
        };
        let identity = state::identity_digest(manifest);
        let needs_create = id.is_none() || recreate || rebuild.is_some();
        let mut actions = Vec::new();
        let mut push = |action: Action| {
            actions.push(PlannedAction {
                destructive: action.destructive(),
                action,
            })
        };
        let applied: &[String] = if id.is_none() {
            push(Action::Create {
                image: manifest.image.clone(),
            });
            &[]
        } else if needs_create {
            push(Action::Recreate {
                from: baseline.map(|r| r.applied_identity_digest.clone()),
                to: identity.clone(),
            });
            &[]
        } else {
            &baseline
                .expect("no rebuild requires a record")
                .applied_packages
        };
        let (install, remove) = state::package_drift(&manifest.packages, applied);
        if !install.is_empty() {
            push(Action::InstallPackages { packages: install });
        }
        if !remove.is_empty() {
            push(Action::RemovePackages { packages: remove });
        }
        if needs_create && !manifest.run.is_empty() {
            push(Action::RunPostInstall {
                count: manifest.run.len(),
            });
        }
        let plan = Plan {
            project_id: store.project_id.clone(),
            container: manifest.name.clone(),
            config_path: manifest.path.clone(),
            requires_force: actions.iter().any(|a| a.destructive),
            actions,
            identity_digest: identity,
            legacy_baseline,
            rebuild,
        };
        Ok(Reconciliation {
            existing,
            record,
            plan,
            needs_create,
        })
    }

    pub fn status(&self, target: &str) -> Result<Status> {
        self.status_loaded(&self.load(Some(target))?, Access::Cli)
    }

    pub(crate) fn status_loaded(&self, manifest: &Manifest, access: Access) -> Result<Status> {
        self.inspect(manifest, access, |store, id| {
            self.status_manifest(manifest, store, id)
        })
    }

    fn status_manifest(
        &self,
        manifest: &Manifest,
        store: ProjectStore,
        id: Option<String>,
    ) -> Result<Status> {
        let name = &manifest.name;
        let record = store.load()?;
        let runtime_state = match &id {
            None => RuntimeState::Missing,
            Some(id) if self.backend.is_running(id)? => RuntimeState::Running,
            Some(_) => RuntimeState::Stopped,
        };
        let baseline = applied_baseline(record.as_ref(), name, id.as_deref());
        let package_baseline = baseline.filter(|r| r.applied_runtime_id.is_some());
        let applied = package_baseline
            .map(|r| r.applied_packages.clone())
            .unwrap_or_default();
        let (install, remove) = package_baseline
            .map(|_| state::package_drift(&manifest.packages, &applied))
            .unwrap_or_default();
        let (config_state, package_state) = match (id.as_deref(), baseline) {
            (None, _) => (SyncState::NotApplicable, SyncState::NotApplicable),
            (Some(_), None) => (SyncState::Unknown, SyncState::Unknown),
            (Some(id), Some(record)) => {
                let config = if self.runtime_policy_drift(manifest, id)?.is_some() {
                    SyncState::Drifted
                } else {
                    match rebuild_reason(manifest, &store, record, id)? {
                        Some((RebuildReason::FingerprintBaselineUnavailable, _)) => {
                            SyncState::Unknown
                        }
                        Some(_) => SyncState::Drifted,
                        None if record.applied_fields.is_none() => SyncState::LegacyMatch,
                        None => SyncState::InSync,
                    }
                };
                let packages = if package_baseline.is_none() {
                    SyncState::Unknown
                } else if install.is_empty() && remove.is_empty() {
                    SyncState::InSync
                } else {
                    SyncState::Drifted
                };
                (config, packages)
            }
        };
        Ok(Status {
            project_id: store.project_id,
            container: manifest.name.clone(),
            config_path: manifest.path.clone(),
            exists: id.is_some(),
            config_in_sync: matches!(config_state, SyncState::InSync),
            runtime_state,
            config_state,
            package_state,
            desired_packages: manifest.packages.clone(),
            applied_packages: applied,
            install,
            remove,
            desired_image: manifest.image.clone(),
            live_image_digest: if let Some(id) = &id {
                self.backend.image_digest(id)?
            } else {
                None
            },
            security_profile: manifest.profile(),
            expires_at: baseline.and_then(|r| r.expires_at),
        })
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

    /// Apply only the package changes from the force-checked plan.
    fn sync_packages(
        &self,
        id: &str,
        manifest: &Manifest,
        actions: Vec<PlannedAction>,
    ) -> Result<bool> {
        let mut changed = false;
        let manager = PackageManager::detect(&manifest.image);
        let options = ExecOptions {
            check: true,
            timeout: Some(provision_timeout()?),
            max_output: Some(PROVISION_OUTPUT_LIMIT),
            ..ExecOptions::default()
        };
        for planned in actions {
            let (verb, script, packages) = match planned.action {
                Action::InstallPackages { packages } => {
                    ("installing", pkgmgr::install_script(manager), packages)
                }
                Action::RemovePackages { packages } => {
                    ("removing", pkgmgr::remove_script(manager), packages)
                }
                _ => continue,
            };
            changed = true;
            logging::progress(&format!("{verb} {}", package_preview(&packages)));
            let command: Vec<String> = ["sh", "-c", &script, "_"]
                .into_iter()
                .map(String::from)
                .chain(packages)
                .collect();
            self.backend.exec(id, &command, &options)?;
        }
        Ok(changed)
    }

    /// Create or reconcile the box described by `target`.
    pub fn ensure(&self, target: Option<&str>, options: EnsureOptions) -> Result<Operation> {
        self.ensure_loaded(&self.load(target)?, options, Access::Cli)
    }

    pub(crate) fn ensure_loaded(
        &self,
        manifest: &Manifest,
        options: EnsureOptions,
        access: Access,
    ) -> Result<Operation> {
        let backend = self.backend.as_ref();
        if manifest.profile() == Profile::Agent {
            backend.check_agent_host()?;
        }
        ensure!(
            backend.runtime_present(),
            "{} is not installed or not in PATH",
            backend.name()
        );
        let store = ProjectStore::for_canonical_path(&manifest.path);
        let operation_id = state::new_operation_id();
        let _session = store.begin_session(&operation_id, "ensure")?;
        let (_project_lock, _name_lock) =
            self.mutation_locks(&store, &manifest.name, options.lock_timeout)?;

        // Make the force decision and the mutations against the same verified container.
        let existing = backend.container_id(&manifest.name)?;
        if let Some(id) = &existing {
            self.verify_access(id, &manifest.name, &store.project_id, access)?;
        }
        let pending = self.plan_manifest(manifest, &store, existing, options.recreate)?;
        ensure!(
            options.force || options.recreate || !pending.plan.requires_force,
            "plan contains destructive actions; rerun with --force"
        );

        let mut rollback = Rollback::default();
        let result = self.reconcile(manifest, &store, &operation_id, pending, &mut rollback);
        match result {
            Ok(operation) => Ok(operation),
            Err(error) => Err(match rollback.undo(backend, &manifest.name) {
                Ok(()) => error,
                Err(rollback) => error.context(format!("rollback failed: {rollback:#}")),
            }),
        }
    }

    fn reconcile(
        &self,
        manifest: &Manifest,
        store: &ProjectStore,
        operation_id: &str,
        pending: Reconciliation,
        rollback: &mut Rollback,
    ) -> Result<Operation> {
        let backend = self.backend.as_ref();
        let name = manifest.name.as_str();
        let Reconciliation {
            existing,
            record,
            plan,
            needs_create,
        } = pending;
        let mut actions = Vec::new();
        let mut warnings = Vec::new();
        let home = home_for(manifest);
        let mut applied_fields = record.as_ref().and_then(|r| r.applied_fields.clone());

        let id = if needs_create {
            let policy = create_policy(manifest, &store.project_id)?;
            policy.validate()?;
            let key = store.ensure_identity_key()?;
            if let Some(id) = existing {
                let backup = format!("{name}.backup-{}", &operation_id[..8]);
                let was_running = backend.is_running(&id)?;
                let original = rollback.backup.insert(Backup {
                    id,
                    was_running,
                    temporary_name: backup,
                });
                if was_running {
                    backend.stop(&original.id)?;
                }
                backend.rename(&original.id, &original.temporary_name)?;
            }
            if !home.exists() {
                std::fs::create_dir_all(&home)
                    .with_context(|| format!("cannot create {}", home.display()))?;
                std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
            }
            let home_str = home.to_string_lossy();
            logging::progress(&format!(
                "{} '{name}' from {}",
                if rollback.backup.is_some() {
                    "recreating"
                } else {
                    "creating"
                },
                manifest.image
            ));
            let request = CreateRequest {
                name,
                image: &manifest.image,
                home_dir: &home_str,
                home_mount: manifest.home_mount,
                policy: &policy,
            };
            let id = match backend.create(&request) {
                Ok(id) => id,
                Err(failure) => {
                    rollback.created = failure.created_id;
                    return Err(failure.error);
                }
            };
            rollback.created = Some(id.clone());
            applied_fields = Some(IdentityFields::new(
                manifest,
                &home,
                &policy.mounts,
                &key,
                &id,
            ));
            let access = if policy.is_agent() {
                Access::AgentOnly
            } else {
                Access::Cli
            };
            self.verify_access(&id, name, &store.project_id, access)?;
            backend.initialize(&id, &request)?;
            actions.push(if rollback.backup.is_some() {
                "recreate"
            } else {
                "create"
            });
            id
        } else {
            existing.context("container disappeared during reconciliation")?
        };

        if self.sync_packages(&id, manifest, plan.actions)? {
            actions.push("sync_packages");
        }

        if needs_create {
            let options = ExecOptions {
                as_user: true,
                agent: Some(manifest.profile() == Profile::Agent),
                workdir: manifest.workdir.clone(),
                runtime_env: manifest.env.clone(),
                check: true,
                timeout: Some(provision_timeout()?),
                max_output: Some(PROVISION_OUTPUT_LIMIT),
                ..ExecOptions::default()
            };
            if !manifest.run.is_empty() {
                let count = manifest.run.len();
                logging::progress(&format!(
                    "running {count} post-install command{}",
                    if count == 1 { "" } else { "s" }
                ));
                for command in &manifest.run {
                    let argv = ["sh".to_string(), "-lc".to_string(), command.clone()];
                    backend.exec(&id, &argv, &options)?;
                }
                actions.push("run_post_install");
            }
            backend.post_install(&id, &home.to_string_lossy())?;
        }

        let now = state::timestamp();
        let mut new_record = ProjectRecord {
            schema_version: state::SCHEMA_VERSION,
            project_id: store.project_id.clone(),
            config_path: manifest.path.clone(),
            container_name: name.to_string(),
            backend: backend.name().to_string(),
            applied_identity_digest: if needs_create {
                plan.identity_digest
            } else {
                record
                    .as_ref()
                    .expect("reusing a baseline requires a record")
                    .applied_identity_digest
                    .clone()
            },
            applied_runtime_id: if needs_create {
                Some(id.clone())
            } else {
                record.as_ref().and_then(|r| r.applied_runtime_id.clone())
            },
            applied_fields,
            applied_packages: manifest.packages.clone(),
            image: manifest.image.clone(),
            image_digest: backend.image_digest(&id)?,
            security_profile: manifest.profile(),
            created_at: record.map(|r| r.created_at).unwrap_or_else(|| now.clone()),
            updated_at: now,
            expires_at: manifest
                .ttl
                .map(|ttl| state::unix_now() + ttl.as_secs_f64()),
        };
        store.save(&mut new_record)?;

        if let Some(backup) = rollback.backup.take()
            && let Err(error) = backend.remove(&backup.id)
        {
            warnings.push(format!(
                "backup cleanup failed for {}: {error:#}",
                backup.id
            ));
        }
        rollback.created = None;
        Ok(Operation {
            operation_id: operation_id.to_string(),
            changed: !actions.is_empty(),
            container: name.to_string(),
            actions,
            warnings,
        })
    }

    /// Run a bounded, non-interactive command in a managed box.
    pub fn exec(&self, target: &str, request: ExecRequest) -> Result<ExecResult> {
        let deadline = Deadline::new(request.timeout);
        self.exec_loaded(&self.load(Some(target))?, request, deadline)
    }

    pub(crate) fn exec_loaded(
        &self,
        manifest: &Manifest,
        request: ExecRequest,
        deadline: Deadline,
    ) -> Result<ExecResult> {
        ensure!(
            !request.argv.is_empty(),
            "at least one command argument is required"
        );
        let agent = manifest.profile() == Profile::Agent;
        ensure!(
            !agent || !request.as_root,
            "root execution is disabled for agent-profile containers"
        );
        let name = &manifest.name;
        let output = self.backend.with_exec_deadline(deadline, &mut || {
            let store = ProjectStore::for_canonical_path(&manifest.path);
            let locks = self.mutation_locks(
                &store,
                name,
                DEFAULT_LOCK_TIMEOUT.min(deadline.remaining()?),
            );
            let (_project_lock, _name_lock) = locks.or_else(|error| {
                deadline.remaining()?;
                Err(error)
            })?;
            deadline.remaining()?;
            let id = self.command_target(manifest, &store.project_id)?;
            self.backend.exec(
                &id,
                &request.argv,
                &ExecOptions {
                    as_user: !request.as_root,
                    check: false,
                    running_only: false,
                    timeout: Some(deadline.remaining()?),
                    max_output: Some(request.max_output),
                    agent: Some(agent),
                    workdir: request.workdir.clone().or_else(|| manifest.workdir.clone()),
                    env: Some(request.env.clone()),
                    runtime_env: manifest.env.clone(),
                },
            )
        });
        let output = match output {
            Err(error) if error.is::<DeadlineExceeded>() => Output {
                timed_out: true,
                exit_code: TIMEOUT_EXIT_CODE,
                ..Output::default()
            },
            result => result?,
        };
        Ok(ExecResult {
            container: name.clone(),
            argv: request.argv,
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            timed_out: output.timed_out,
            truncated: output.truncated,
        })
    }

    /// Open an interactive shell in a managed desktop box.
    pub fn enter(&self, target: &str) -> Result<i32> {
        let manifest = self.load(Some(target))?;
        ensure!(
            manifest.profile() != Profile::Agent,
            "interactive enter is disabled for agent-profile containers; use 'zaribox exec'"
        );
        ensure!(
            self.backend.runtime_present(),
            "{} is not installed or not in PATH",
            self.backend.name()
        );
        let name = &manifest.name;
        let store = ProjectStore::for_canonical_path(&manifest.path);
        let (_project_lock, _name_lock) =
            self.mutation_locks(&store, name, DEFAULT_LOCK_TIMEOUT)?;
        let id = self.command_target(&manifest, &store.project_id)?;
        logging::log(&format!("Entering '{name}'..."));
        self.backend
            .enter(&id, &manifest.env)
            .context("enter failed")
    }

    /// Stop and remove a managed box and its state; the home is preserved.
    pub fn destroy(&self, target: &str, lock_timeout: Duration) -> Result<Operation> {
        self.destroy_loaded(&self.load(Some(target))?, lock_timeout, Access::Cli)
    }

    pub(crate) fn destroy_loaded(
        &self,
        manifest: &Manifest,
        lock_timeout: Duration,
        access: Access,
    ) -> Result<Operation> {
        let name = &manifest.name;
        let store = ProjectStore::for_canonical_path(&manifest.path);
        let (_project_lock, _name_lock) = self.mutation_locks(&store, name, lock_timeout)?;
        let mut actions = Vec::new();
        if let Some(id) = self.backend.container_id(name)? {
            self.remove_owned(&id, name, &store.project_id, access)?;
            actions.push("destroy");
        }
        store.clear()?;
        Ok(Operation {
            operation_id: state::new_operation_id(),
            changed: !actions.is_empty(),
            container: name.clone(),
            actions,
            warnings: Vec::new(),
        })
    }

    /// Add explicitly installed packages to the manifest.
    pub fn export(&self, target: &str) -> Result<Vec<String>> {
        let manifest = self.load(Some(target))?;
        let name = &manifest.name;
        let store = ProjectStore::for_canonical_path(&manifest.path);
        let (_project_lock, _name_lock) =
            self.mutation_locks(&store, name, DEFAULT_LOCK_TIMEOUT)?;
        let id = self.owned_command_target(&manifest, &store.project_id)?;
        let legacy = self.check_desktop_command_policy(&manifest, &id, true)?;
        logging::progress(&format!("reading installed packages from '{name}'"));
        let script = pkgmgr::list_script(PackageManager::detect(&manifest.image));
        let command = ["sh".to_string(), "-c".to_string(), script];
        // A failed listing must not be mistaken for "nothing new installed".
        let options = ExecOptions {
            as_user: legacy || manifest.profile() == Profile::Agent,
            agent: Some(manifest.profile() == Profile::Agent),
            check: true,
            running_only: legacy,
            ..ExecOptions::default()
        };
        let output = self.backend.exec(&id, &command, &options)?;
        let declared: BTreeSet<_> = manifest.packages.iter().map(String::as_str).collect();
        let installed: BTreeSet<_> = output
            .stdout
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        let added: Vec<_> = installed
            .difference(&declared)
            .map(|p| p.to_string())
            .collect();
        if added.is_empty() {
            return Ok(added);
        }
        let merged: Vec<_> = declared.union(&installed).map(|p| p.to_string()).collect();
        write_packages(&manifest, &merged)?;
        if let Some(mut record) = store.load()?
            && applied_baseline(Some(&record), name, Some(&id)).is_some()
        {
            record.applied_packages = merged;
            store.save(&mut record)?;
        }
        Ok(added)
    }

    pub fn list(&self) -> Result<Vec<BoxSummary>> {
        state::all_records()
            .into_iter()
            .map(|record| {
                let exists = self.backend.container_exists(&record.container_name)?;
                let running = exists && self.backend.is_running(&record.container_name)?;
                Ok(BoxSummary::from_record(record, exists, running))
            })
            .collect()
    }

    pub(crate) fn agent_record_in(record: &ProjectRecord, root: &Path) -> bool {
        record.security_profile == Profile::Agent
            && record.config_path.starts_with(root)
            && record.project_id == state::canonical_project_id(&record.config_path)
            && paths::canonical(&record.config_path) == record.config_path
    }

    pub(crate) fn list_agents_in(&self, root: &Path) -> Result<Vec<BoxSummary>> {
        let in_scope = |record: &ProjectRecord| Self::agent_record_in(record, root);
        let mut boxes = Vec::new();
        for record in state::all_records().into_iter().filter(&in_scope) {
            let store = ProjectStore::for_id(record.project_id);
            let start = Instant::now();
            let _project_lock = store.lock(DEFAULT_LOCK_TIMEOUT)?;
            let Some(record) = store.load()?.filter(&in_scope) else {
                continue;
            };
            let _name_lock = state::lock_runtime_name(
                &self.runtime_lock_root,
                &record.container_name,
                DEFAULT_LOCK_TIMEOUT.saturating_sub(start.elapsed()),
            )?;
            if record.project_id != store.project_id || !in_scope(&record) {
                continue;
            }
            let id = self.backend.container_id(&record.container_name)?;
            let running = if let Some(id) = &id {
                if !self.matches_agent_id(id, &store.project_id)? {
                    continue;
                }
                self.backend.is_running(id)?
            } else {
                false
            };
            boxes.push(BoxSummary::from_record(record, id.is_some(), running));
        }
        Ok(boxes)
    }

    /// Remove expired boxes and abandoned operation leases.
    pub fn cleanup(&self) -> CleanupReport {
        self.cleanup_where(Access::Cli, |_| true)
    }

    /// Like [`cleanup`], but scoped to AgentBoxes under an already canonical root.
    pub fn cleanup_in(&self, root: &Path) -> CleanupReport {
        self.cleanup_where(Access::AgentOnly, |record| {
            Self::agent_record_in(record, root)
        })
    }

    fn cleanup_where(
        &self,
        access: Access,
        include: impl Fn(&ProjectRecord) -> bool,
    ) -> CleanupReport {
        let now = state::unix_now();
        let mut report = CleanupReport {
            removed: state::cleanup_expired_sessions(now),
            errors: Vec::new(),
        };
        let expired = state::all_records()
            .into_iter()
            .filter(|r| r.expires_at.is_some_and(|at| at <= now))
            .filter(&include);
        for record in expired {
            if let Err(error) =
                self.remove_expired(&record.project_id, access, &include, &mut report.removed)
            {
                report.errors.push(format!(
                    "cleanup for project {} ('{}'): {error:#}",
                    record.project_id, record.container_name
                ));
            }
        }
        report
    }

    /// The discovery snapshot is only a hint. Use the locked record, never a
    /// fresh manifest, for the removal target and its ownership/scope checks.
    fn remove_expired(
        &self,
        project_id: &str,
        access: Access,
        include: &impl Fn(&ProjectRecord) -> bool,
        removed: &mut Vec<String>,
    ) -> Result<()> {
        let lock_timeout = Duration::from_millis(100);
        let start = Instant::now();
        let store = ProjectStore::for_id(project_id.to_owned());
        let _lock = store.lock(lock_timeout)?;
        let Some(record) = store.load()? else {
            return Ok(());
        };
        let due =
            || record.expires_at.is_some_and(|at| at <= state::unix_now()) && include(&record);
        if !due() {
            return Ok(());
        }
        let name = &record.container_name;
        let _name_lock = state::lock_runtime_name(
            &self.runtime_lock_root,
            name,
            lock_timeout.saturating_sub(start.elapsed()),
        )?;
        if !due() {
            return Ok(());
        }
        ensure!(
            record.project_id == store.project_id,
            "project ID in state does not match its store"
        );
        ensure!(
            record.backend == self.backend.name(),
            "recorded runtime '{}' is not supported",
            record.backend
        );
        ensure!(
            self.backend.runtime_present(),
            "{} is not installed or not in PATH",
            self.backend.name()
        );
        if let Some(id) = self.backend.container_id(name)? {
            self.remove_owned(&id, name, &store.project_id, access)?;
            removed.push(record.container_name);
        }
        store.clear()
    }

    fn verify_access(&self, id: &str, name: &str, project_id: &str, access: Access) -> Result<()> {
        match access {
            Access::Cli => self.verify_owned_id(id, name, project_id),
            Access::AgentOnly => self.verify_agent_id(id, name, project_id),
        }
    }

    fn remove_owned(&self, id: &str, name: &str, project_id: &str, access: Access) -> Result<()> {
        self.verify_access(id, name, project_id, access)?;
        logging::progress(&format!("removing '{name}'"));
        if self.backend.is_running(id)? {
            self.backend
                .stop(id)
                .with_context(|| format!("stopping '{name}' ({id})"))?;
        }
        self.backend
            .remove(id)
            .with_context(|| format!("removing '{name}' ({id})"))
    }
}

/// Short package list for progress lines.
fn package_preview(packages: &[String]) -> String {
    const MAX: usize = 6;
    if packages.len() <= MAX {
        packages.join(", ")
    } else {
        format!("{} packages", packages.len())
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

/// Undo state for a failed `ensure`.
#[derive(Default)]
struct Rollback {
    created: Option<String>,
    backup: Option<Backup>,
}

struct Backup {
    id: String,
    was_running: bool,
    temporary_name: String,
}

impl Rollback {
    fn undo(self, backend: &dyn Backend, name: &str) -> Result<()> {
        let mut failures = Vec::new();
        if let Some(id) = self.created
            && let Err(error) = backend.remove(&id)
        {
            failures.push(format!("removing replacement {id}: {error:#}"));
        }
        if let Some(backup) = self.backup {
            // A rename error need not prove the original is still at its old name.
            let restore = match backend.container_id(name) {
                Ok(Some(id)) if id == backup.id => Ok(()),
                Ok(Some(id)) => Err(anyhow::anyhow!("name is occupied by {id}")),
                Ok(None) => backend.rename(&backup.id, name),
                Err(error) => Err(error),
            };
            if let Err(error) = restore {
                failures.push(format!(
                    "restoring '{}' ({}) to '{name}': {error:#}",
                    backup.temporary_name, backup.id
                ));
            } else if backup.was_running
                && let Err(error) = backend.start(&backup.id)
            {
                failures.push(format!("restarting '{name}' ({}): {error:#}", backup.id));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::{CreateFailure, LABEL_PROFILE};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Isolated state/data directories; holds a global lock because tests
    /// share the process environment.
    pub(crate) struct Sandbox {
        pub dir: tempfile::TempDir,
        _guard: MutexGuard<'static, ()>,
    }

    impl Sandbox {
        pub(crate) fn new() -> Self {
            let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            // SAFETY: serialised by ENV_LOCK; no other thread reads these.
            unsafe {
                std::env::set_var("ZARIBOX_STATE_HOME", dir.path().join("state"));
                std::env::set_var("XDG_DATA_HOME", dir.path().join("data"));
                std::env::remove_var("ZARIBOX_ALLOWED_MOUNT_ROOTS");
                std::env::remove_var("ZARIBOX_PROVISION_TIMEOUT");
            }
            Self { dir, _guard: guard }
        }

        pub(crate) fn manifest(&self, file: &str, body: &str) -> PathBuf {
            let path = self.dir.path().join(file);
            std::fs::write(&path, body).unwrap();
            path
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeState {
        pub containers: BTreeMap<String, StringMap>,
        ids: BTreeMap<String, String>,
        next_id: usize,
        pub calls: Vec<String>,
        exec_users: Vec<bool>,
        exec_envs: Vec<Option<StringMap>>,
        pub installed: String,
        pub fail_create: bool,
        occupied_on_create: bool,
        before_create: Option<Box<dyn FnOnce()>>,
        pub fail_exec: bool,
        pub fail_remove: Option<String>,
        existence_alias: bool,
        fail_stop: bool,
        fail_after_rename: bool,
        fail_inspect: Option<String>,
        stopped: bool,
    }

    impl FakeState {
        fn container_name<'a>(&'a self, target: &'a str) -> &'a str {
            self.ids.get(target).map_or_else(
                || target.strip_prefix("existing-").unwrap_or(target),
                String::as_str,
            )
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeBackend(pub Rc<RefCell<FakeState>>);

    impl Backend for FakeBackend {
        fn check_agent_host(&self) -> Result<()> {
            Ok(())
        }

        fn runtime_present(&self) -> bool {
            true
        }
        fn container_exists(&self, name: &str) -> Result<bool> {
            let state = self.0.borrow();
            Ok(state.existence_alias || state.containers.contains_key(name))
        }
        fn container_id(&self, name: &str) -> Result<Option<String>> {
            let state = self.0.borrow();
            Ok(state.containers.get(name).map(|_| {
                state
                    .ids
                    .iter()
                    .find(|(_, target)| *target == name)
                    .map_or_else(|| format!("existing-{name}"), |(id, _)| id.clone())
            }))
        }
        fn create(&self, request: &CreateRequest<'_>) -> Result<String, CreateFailure> {
            let before_create = self.0.borrow_mut().before_create.take();
            if let Some(before_create) = before_create {
                before_create();
            }
            let mut state = self.0.borrow_mut();
            state.calls.push(format!("create {}", request.name));
            if state.occupied_on_create {
                state
                    .containers
                    .insert(request.name.into(), StringMap::new());
                return Err(anyhow::anyhow!("create failed: name already in use").into());
            }
            if state.fail_create {
                return Err(anyhow::anyhow!("create failed").into());
            }
            let mut labels = request.policy.labels.clone();
            labels.insert(LABEL_MANAGED.into(), "true".into());
            labels.insert(LABEL_PROFILE.into(), request.policy.profile.as_str().into());
            if request.policy.is_agent() {
                labels.insert(
                    crate::engine::LABEL_AGENT_START_POLICY.into(),
                    crate::engine::AGENT_START_POLICY.into(),
                );
            } else {
                labels.insert(
                    crate::engine::LABEL_DESKTOP_SESSION.into(),
                    request.policy.desktop_session.runtime_label().into(),
                );
            }
            state.containers.insert(request.name.into(), labels);
            state.next_id += 1;
            let id = format!("id-{}", state.next_id);
            state.ids.insert(id.clone(), request.name.into());
            Ok(id)
        }
        fn initialize(&self, _: &str, _: &CreateRequest<'_>) -> Result<()> {
            Ok(())
        }
        fn exec(&self, name: &str, command: &[String], options: &ExecOptions) -> Result<Output> {
            let mut state = self.0.borrow_mut();
            if options.running_only {
                ensure!(!state.stopped, "legacy DevBox has stopped");
            }
            state.exec_users.push(options.as_user);
            state.exec_envs.push(options.effective_env(1000));
            state
                .calls
                .push(format!("exec {name} {}", command.join(" ")));
            if state.fail_exec {
                ensure!(!options.check, "exec failed");
                return Ok(Output {
                    exit_code: 1,
                    ..Output::default()
                });
            }
            Ok(Output {
                stdout: state.installed.clone(),
                ..Output::default()
            })
        }
        fn with_exec_deadline(
            &self,
            _: Deadline,
            operation: &mut dyn FnMut() -> Result<Output>,
        ) -> Result<Output> {
            operation()
        }
        fn enter(&self, target: &str, _: &StringMap) -> Result<i32> {
            self.0.borrow_mut().calls.push(format!("enter {target}"));
            Ok(0)
        }
        fn post_install(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn start(&self, name: &str) -> Result<()> {
            self.0.borrow_mut().calls.push(format!("start {name}"));
            Ok(())
        }
        fn stop(&self, name: &str) -> Result<()> {
            let mut state = self.0.borrow_mut();
            state.calls.push(format!("stop {name}"));
            ensure!(!state.fail_stop, "stop failed");
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<()> {
            let mut state = self.0.borrow_mut();
            state.calls.push(format!("rm {name}"));
            ensure!(state.fail_remove.as_deref() != Some(name), "remove failed");
            let target = state.container_name(name).to_owned();
            state.containers.remove(&target);
            state.ids.retain(|_, n| *n != target);
            Ok(())
        }
        fn rename(&self, name: &str, new_name: &str) -> Result<()> {
            let mut state = self.0.borrow_mut();
            state.calls.push(format!("rename {name} {new_name}"));
            ensure!(
                !state.containers.contains_key(new_name),
                "name already in use"
            );
            let target = state.container_name(name).to_owned();
            let labels = state.containers.remove(&target).context("missing")?;
            state.containers.insert(new_name.into(), labels);
            state.ids.insert(name.into(), new_name.into());
            ensure!(
                !std::mem::take(&mut state.fail_after_rename),
                "rename result unavailable"
            );
            Ok(())
        }
        fn label(&self, name: &str, key: &str) -> Result<Option<String>> {
            let state = self.0.borrow();
            ensure!(
                state.fail_inspect.as_deref() != Some(name),
                "inspection unavailable"
            );
            Ok(state
                .containers
                .get(state.container_name(name))
                .and_then(|l| l.get(key).cloned()))
        }
        fn image_digest(&self, _: &str) -> Result<Option<String>> {
            Ok(Some("sha256:feed".into()))
        }
        fn is_running(&self, _: &str) -> Result<bool> {
            Ok(!self.0.borrow().stopped)
        }
    }

    pub(crate) fn service() -> (Service, Rc<RefCell<FakeState>>) {
        let backend = FakeBackend::default();
        let state = Rc::clone(&backend.0);
        (fake_service(backend), state)
    }

    fn fake_service(backend: FakeBackend) -> Service {
        Service {
            backend: Box::new(backend),
            runtime_lock_root: state::state_root().join("test-runtime-locks"),
        }
    }

    fn arg(path: &Path) -> Option<&str> {
        path.to_str()
    }

    #[test]
    fn runtime_env_is_only_forwarded_to_user_commands() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: archlinux\n  Packages: [git]\n  Run: [true-command]\n  Env: { LD_PRELOAD: /workspace/custom.so, KEEP: manifest, REPLACE: manifest, HOME: /bad }\n",
        );
        let (service, fake) = service();
        let manifest = service.load(arg(&path)).unwrap();
        service
            .ensure_loaded(&manifest, EnsureOptions::default(), Access::AgentOnly)
            .unwrap();
        let mut request = ExecRequest::new(vec!["true".into()]);
        request.env.insert("REPLACE".into(), "request".into());
        service.exec(path.to_str().unwrap(), request).unwrap();

        let fake = fake.borrow();
        assert_eq!(fake.exec_users, [false, true, true]);
        assert!(fake.exec_envs[0].is_none());
        let run = fake.exec_envs[1].as_ref().unwrap();
        assert_eq!(run["LD_PRELOAD"], "/workspace/custom.so");
        assert_eq!(run["REPLACE"], "manifest");
        assert!(!run.contains_key("HOME"));
        let user_exec = fake.exec_envs[2].as_ref().unwrap();
        assert_eq!(user_exec["KEEP"], "manifest");
        assert_eq!(user_exec["REPLACE"], "request");
        assert!(!user_exec.contains_key("HOME"));
        let mut changed = manifest.clone();
        changed.env.insert("KEEP".into(), "changed".into());
        assert!(
            service
                .plan_loaded(&changed, Access::Cli)
                .unwrap()
                .requires_force
        );
    }

    #[test]
    fn rebuild_plan_explains_changed_fields_without_exposing_values() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "dev.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  Labels: { private-label: old-label-value }\nRuntime:\n  Image: archlinux\n  Env: { PRIVATE_KEY_NAME: old-private-value }\n  Run: [old-raw-command]\n",
        );
        let (service, _) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let mut manifest = service.load(arg(&path)).unwrap();
        manifest
            .env
            .insert("PRIVATE_KEY_NAME".into(), "new-private-value".into());
        manifest.run = vec!["new-raw-command".into()];
        manifest
            .labels
            .insert("private-label".into(), "private-label-value".into());
        let plan = to_value(service.plan_loaded(&manifest, Access::Cli).unwrap()).unwrap();
        assert_eq!(plan["requires_force"], true);
        assert_eq!(plan["actions"][0]["kind"], "recreate");
        assert_eq!(plan["rebuild"]["reason"], "config_changed");
        assert_eq!(
            plan["rebuild"]["changed_fields"],
            json!(["env", "labels", "run"])
        );
        assert_eq!(
            plan["rebuild"]["preserves"],
            json!({"home": true, "bind_mount_sources": true, "container_writable_layer": false})
        );
        let record = to_value(ProjectStore::new(&path).load().unwrap().unwrap()).unwrap();
        assert!(record["applied_fields"].is_object());
        for text in [plan.to_string(), record.to_string()] {
            for secret in [
                "PRIVATE_KEY_NAME",
                "private-value",
                "raw-command",
                "private-label",
            ] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    #[test]
    fn field_fingerprints_are_runtime_bound_and_unusable_without_the_local_key() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "dev.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: archlinux\n  Env: { PRIVATE: low-entropy-sentinel }\n",
        );
        let (service, _) = service();
        let store = ProjectStore::new(&path);
        let key_path = state::state_root()
            .join("locks")
            .join(format!("{}.identity-key", store.project_id));
        assert!(!key_path.exists());
        service.plan(arg(&path)).unwrap();
        assert!(!key_path.exists());
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let first = to_value(store.load().unwrap().unwrap()).unwrap();
        let mode = key_path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    recreate: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        let second = to_value(store.load().unwrap().unwrap()).unwrap();
        let env = &first["applied_fields"]["env"];
        assert!(env.is_string());
        assert_ne!(
            env,
            &json!(state::sha256_hex(r#"{"PRIVATE":"low-entropy-sentinel"}"#))
        );
        assert_ne!(env, &second["applied_fields"]["env"]);

        std::fs::remove_file(&key_path).unwrap();
        let plan = to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(
            plan["rebuild"]["reason"],
            "fingerprint_baseline_unavailable"
        );
        assert_eq!(plan["rebuild"]["changed_fields"], json!([]));
        let status = to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status["config_state"], "unknown");
        assert!(!key_path.exists());
    }

    #[test]
    fn plan_compares_resolved_mount_sources() {
        let sandbox = Sandbox::new();
        let first = sandbox.dir.path().join("first");
        let second = sandbox.dir.path().join("second");
        let link = sandbox.dir.path().join("link");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: alpine\nWorkspace:\n  Mounts: [{ Source: link, Target: /work }]\n",
        );
        let (service, _) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        assert!(service.plan(arg(&path)).unwrap().actions.is_empty());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        let plan = service.plan(arg(&path)).unwrap();
        assert_eq!(plan.rebuild.unwrap().changed_fields, ["mounts"]);
    }

    #[test]
    fn legacy_desktop_session_requires_rebuild_and_cannot_be_entered() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut()
            .containers
            .get_mut("dev")
            .unwrap()
            .remove("io.zaribox.desktop-session");
        let plan = serde_json::to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(plan["rebuild"]["reason"], "desktop_session_policy_outdated");
        assert_eq!(plan["requires_force"], true);
        let target = path.to_str().unwrap();
        let status = serde_json::to_value(service.status(target).unwrap()).unwrap();
        assert_eq!(status["config_state"], "drifted");
        assert!(format!("{:#}", service.enter(target).unwrap_err()).contains("--recreate"));
        assert!(
            fake.borrow()
                .calls
                .iter()
                .all(|call| !call.starts_with("enter "))
        );
    }

    #[test]
    fn desktop_session_opt_ins_report_drift_until_rebuild() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        std::fs::write(
            &path,
            "Image: archlinux\nGraphics: true\nAudio: true\nRun: [test-command]\n",
        )
        .unwrap();
        let target = path.to_str().unwrap();
        let plan = serde_json::to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(
            plan["rebuild"]["changed_fields"],
            serde_json::json!(["audio", "graphics", "run"])
        );
        let status = serde_json::to_value(service.status(target).unwrap()).unwrap();
        assert_eq!(status["config_state"], "drifted");
        assert!(format!("{:#}", service.enter(target).unwrap_err()).contains("--recreate"));
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    force: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        assert_eq!(
            fake.borrow().containers["dev"]["io.zaribox.desktop-session"],
            "sockets-v1:graphics,audio"
        );
        assert!(
            fake.borrow()
                .calls
                .iter()
                .any(|call| call.ends_with("test-command"))
        );
        assert!(service.plan(arg(&path)).unwrap().actions.is_empty());
        assert_eq!(service.enter(target).unwrap(), 0);
    }

    #[test]
    fn legacy_plan_keeps_the_old_digest_baseline_until_a_rebuild() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, _) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let store = ProjectStore::new(&path);
        let mut legacy = store.load().unwrap().unwrap();
        legacy.applied_identity_digest = state::identity_digest(&service.load(arg(&path)).unwrap());
        legacy.applied_fields = None;
        legacy.applied_runtime_id = None;
        store.save(&mut legacy).unwrap();

        let plan = to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(plan["actions"], json!([]));
        assert_eq!(plan["legacy_baseline"], true);
        assert_eq!(plan["identity_digest"], legacy.applied_identity_digest);
        let status = to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status["config_state"], "legacy_match");
        assert_eq!(status["config_in_sync"], false);
        assert_eq!(status["package_state"], "unknown");
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        assert!(store.load().unwrap().unwrap().applied_fields.is_none());

        std::fs::write(path.as_path(), "Image: ubuntu\n").unwrap();
        let plan = to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(plan["rebuild"]["reason"], "legacy_identity_changed");
        assert_eq!(plan["rebuild"]["changed_fields"], json!([]));
        assert_eq!(
            plan["actions"][0]["details"]["from"],
            legacy.applied_identity_digest
        );
        assert_eq!(plan["actions"][0]["details"]["to"], plan["identity_digest"]);
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    force: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        assert!(store.load().unwrap().unwrap().applied_fields.is_some());
    }

    #[test]
    fn legacy_agent_startup_policy_requires_rebuild_even_with_matching_digest() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: archlinux\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let store = ProjectStore::new(&path);
        let mut legacy = store.load().unwrap().unwrap();
        legacy.applied_fields = None;
        legacy.applied_runtime_id = None;
        store.save(&mut legacy).unwrap();
        fake.borrow_mut()
            .containers
            .get_mut("agent")
            .unwrap()
            .remove(crate::engine::LABEL_AGENT_START_POLICY);

        let plan = to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(plan["rebuild"]["reason"], "agent_startup_policy_outdated");
        assert_eq!(plan["rebuild"]["changed_fields"], json!([]));
        assert_eq!(plan["requires_force"], true);
        let status = to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status["config_state"], "drifted");
        assert!(
            service
                .ensure(arg(&path), EnsureOptions::default())
                .unwrap_err()
                .to_string()
                .contains("--force")
        );
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    force: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        assert!(service.plan(arg(&path)).unwrap().actions.is_empty());
    }

    #[test]
    fn export_does_not_update_another_runtimes_package_baseline() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\nPackages: [git]\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().ids.clear();
        fake.borrow_mut().installed = "vim\n".into();
        assert_eq!(service.export(path.to_str().unwrap()).unwrap(), ["vim"]);
        let record = ProjectStore::new(&path).load().unwrap().unwrap();
        assert_eq!(record.applied_packages, ["git"]);
    }

    #[test]
    fn replacement_runtime_has_no_applied_baseline() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\nPackages: [git]\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().ids.clear(); // Same name and ownership, different runtime ID.

        let status = to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status["config_state"], "unknown");
        assert_eq!(status["package_state"], "unknown");
        assert_eq!(status["applied_packages"], json!([]));
        assert_eq!(status["install"], json!([]));
        assert_eq!(status["remove"], json!([]));
        let plan = to_value(service.plan(arg(&path)).unwrap()).unwrap();
        assert_eq!(plan["rebuild"]["reason"], "runtime_identity_changed");
        assert_eq!(plan["actions"][0]["details"]["from"], json!(null));
        assert_eq!(plan["actions"][1]["details"]["packages"], json!(["git"]));
        assert!(
            service
                .ensure(arg(&path), EnsureOptions::default())
                .is_err()
        );
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    force: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        let record = to_value(ProjectStore::new(&path).load().unwrap().unwrap()).unwrap();
        assert_eq!(record["applied_runtime_id"], "id-2");
        assert_eq!(
            record["applied_identity_digest"],
            state::identity_digest(&service.load(arg(&path)).unwrap())
        );
        let status = to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status["config_state"], "in_sync");
        assert_eq!(status["package_state"], "in_sync");
        assert_eq!(
            status["desired_image"],
            "docker.io/library/archlinux:latest"
        );
        assert_eq!(status["live_image_digest"], "sha256:feed");
    }

    #[test]
    fn status_reports_runtime_config_and_package_state_independently() {
        use serde_json::{json, to_value};

        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\nPackages: [git]\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let status = || to_value(service.status(path.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(status()["runtime_state"], "running");

        fake.borrow_mut().stopped = true;
        std::fs::write(&path, "Image: archlinux\nPackages: [curl]\n").unwrap();
        let stopped = status();
        assert_eq!(stopped["runtime_state"], "stopped");
        assert_eq!(stopped["config_state"], "in_sync");
        assert_eq!(stopped["package_state"], "drifted");
        assert_eq!(stopped["install"], json!(["curl"]));
        assert_eq!(stopped["remove"], json!(["git"]));

        std::fs::write(&path, "Image: ubuntu\nPackages: [git]\n").unwrap();
        let drifted = status();
        assert_eq!(drifted["config_state"], "drifted");
        assert_eq!(drifted["package_state"], "in_sync");

        fake.borrow_mut().containers.clear();
        std::fs::write(&path, "Image: archlinux\nPackages: [git]\n").unwrap();
        let missing = status();
        assert_eq!(missing["runtime_state"], "missing");
        assert_eq!(missing["config_state"], "not_applicable");
        assert_eq!(missing["package_state"], "not_applicable");
        assert_eq!(missing["exists"], false);
        assert_eq!(missing["config_in_sync"], false);
        assert_eq!(missing["applied_packages"], json!([]));
        assert_eq!(missing["install"], json!([]));
    }

    #[test]
    fn explicit_recreate_reinstalls_packages_when_in_sync() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "dev.yaml",
            "Image: archlinux\nPackages: [git]\nRun: [echo hi]\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        assert!(service.plan(arg(&path)).unwrap().actions.is_empty());
        fake.borrow_mut().calls.clear();
        let op = service
            .ensure(
                arg(&path),
                EnsureOptions {
                    recreate: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        assert_eq!(
            op.actions,
            ["recreate", "sync_packages", "run_post_install"]
        );
        assert!(
            fake.borrow()
                .calls
                .iter()
                .any(|c| c.starts_with("exec id-2 ") && c.ends_with(" _ git"))
        );
    }

    #[test]
    fn create_then_reconcile_packages() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "dev.yaml",
            "Image: archlinux\nPackages: [git]\nRun: [echo hi]\n",
        );
        let (service, fake) = service();

        let plan = service.plan(arg(&path)).unwrap();
        let kinds: Vec<_> = plan.actions.iter().map(|a| a.action.clone()).collect();
        assert!(matches!(kinds[0], Action::Create { .. }));
        assert_eq!(
            kinds[1],
            Action::InstallPackages {
                packages: vec!["git".into()]
            }
        );
        assert_eq!(kinds[2], Action::RunPostInstall { count: 1 });
        let json = serde_json::to_value(&plan.actions[0]).unwrap();
        assert_eq!(json["kind"], "create");
        assert_eq!(
            json["details"]["image"],
            "docker.io/library/archlinux:latest"
        );

        let op = service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        assert_eq!(op.actions, ["create", "sync_packages", "run_post_install"]);
        assert!(
            fake.borrow()
                .calls
                .iter()
                .any(|c| c.contains("pacman -Syu --noconfirm \"$@\" _ git"))
        );
        assert!(default_home("dev").is_dir());

        // In sync: nothing to do.
        assert!(service.plan(arg(&path)).unwrap().actions.is_empty());
        assert_eq!(service.list().unwrap()[0].name, "dev");
        assert!(service.status("dev").unwrap().config_in_sync);

        // Removing a package is destructive.
        std::fs::write(&path, "Image: archlinux\nRun: [echo hi]\n").unwrap();
        let error = service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap_err();
        assert!(error.to_string().contains("--force"));
        let force = EnsureOptions {
            force: true,
            ..EnsureOptions::default()
        };
        assert_eq!(
            service.ensure(arg(&path), force).unwrap().actions,
            ["sync_packages"]
        );
        assert!(
            fake.borrow()
                .calls
                .iter()
                .any(|c| c.contains("pacman -Rns --noconfirm \"$@\" _ git"))
        );
        assert!(!service.ensure(arg(&path), force).unwrap().changed);
    }

    #[test]
    fn recreate_keeps_backup_until_success() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();

        std::fs::write(&path, "Image: ubuntu\n").unwrap();
        fake.borrow_mut().fail_create = true;
        let force = EnsureOptions {
            force: true,
            ..EnsureOptions::default()
        };
        assert!(service.ensure(arg(&path), force).is_err());
        {
            let state = fake.borrow();
            assert_eq!(state.containers.keys().collect::<Vec<_>>(), ["dev"]);
            assert_eq!(state.calls.last().unwrap(), "start id-1");
        }

        fake.borrow_mut().fail_create = false;
        let op = service.ensure(arg(&path), force).unwrap();
        assert_eq!(op.actions, ["recreate"]);
        assert_eq!(fake.borrow().containers.keys().collect::<Vec<_>>(), ["dev"]);
    }

    #[test]
    fn same_runtime_name_serializes_different_projects() {
        let sandbox = Sandbox::new();
        let first = sandbox.manifest("first.yaml", "Name: shared\nImage: archlinux\n");
        let second = sandbox.manifest("second.yaml", "Name: shared\nImage: archlinux\n");
        let (service, fake) = service();
        let competing = fake_service(FakeBackend(Rc::clone(&fake)));
        fake.borrow_mut().before_create = Some(Box::new(move || {
            let error = competing
                .ensure(
                    arg(&second),
                    EnsureOptions {
                        lock_timeout: Duration::ZERO,
                        ..EnsureOptions::default()
                    },
                )
                .unwrap_err();
            assert!(error.to_string().contains("runtime name lock"), "{error:#}");
        }));
        service
            .ensure(arg(&first), EnsureOptions::default())
            .unwrap();
        assert_eq!(
            fake.borrow()
                .calls
                .iter()
                .filter(|c| *c == "create shared")
                .count(),
            1
        );
    }

    #[test]
    fn failed_create_preserves_unverified_container_and_reports_failed_restore() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().occupied_on_create = true;
        let error = service
            .ensure(
                arg(&path),
                EnsureOptions {
                    recreate: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("create failed"), "{message}");
        assert!(message.contains("rollback failed"), "{message}");
        let fake = fake.borrow();
        assert_eq!(fake.containers.get("dev"), Some(&StringMap::new()));
        assert!(fake.containers.contains_key(fake.container_name("id-1")));
        assert!(!fake.calls.iter().any(|call| call.starts_with("rm ")));
    }

    #[test]
    fn rollback_uses_create_cidfile_even_when_the_process_fails() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let id = "a".repeat(64);
        for cidfile_content in [Some(id.as_str()), None, Some("incomplete")] {
            let stdout_id = id.clone();
            let content = cidfile_content.map(str::to_string);
            let removals = Rc::new(RefCell::new(Vec::new()));
            let log = Rc::clone(&removals);
            let runtime = sandbox.dir.path().join("no-runtime");
            let backend = PodmanBackend::with_hooks(
                Box::new(move |args, _| {
                    let output = match args[1].as_str() {
                        "create" => {
                            if let Some(content) = &content {
                                let index = args.iter().position(|arg| arg == "--cidfile").unwrap();
                                std::fs::write(&args[index + 1], content).unwrap();
                            }
                            Output {
                                exit_code: 125,
                                stderr: "create process failed".into(),
                                stdout: stdout_id.clone(),
                                ..Output::default()
                            }
                        }
                        "ps" => Output::default(),
                        "rm" => {
                            log.borrow_mut().push(args.to_vec());
                            Output::default()
                        }
                        unexpected => panic!("unexpected Podman command: {unexpected}"),
                    };
                    Ok(output)
                }),
                Box::new(|_| panic!("unexpected interactive runner")),
                Box::new(std::collections::HashMap::from([(
                    "XDG_RUNTIME_DIR".into(),
                    runtime.to_string_lossy().into_owned(),
                )])),
                sandbox.dir.path().join("no-x11"),
            );
            let service = Service {
                backend: Box::new(backend),
                runtime_lock_root: sandbox.dir.path().join("runtime-locks"),
            };
            let error = service
                .ensure(arg(&path), EnsureOptions::default())
                .unwrap_err();
            assert!(format!("{error:#}").contains("create process failed"));
            let expected = if cidfile_content == Some(id.as_str()) {
                vec![vec![
                    "podman".into(),
                    "rm".into(),
                    "--force".into(),
                    "--filter".into(),
                    format!("id=^{id}$"),
                ]]
            } else {
                Vec::<Vec<String>>::new()
            };
            assert_eq!(*removals.borrow(), expected);
        }
    }

    #[test]
    fn rollback_removes_known_replacement_when_inspection_fails() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().fail_inspect = Some("id-2".into());
        let error = service
            .ensure(
                arg(&path),
                EnsureOptions {
                    recreate: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "inspection unavailable");
        let state = fake.borrow();
        assert_eq!(state.container_name("id-1"), "dev");
        assert!(!state.ids.contains_key("id-2"));
        assert!(state.calls.iter().any(|call| call == "rm id-2"));
    }

    #[test]
    fn rollback_restores_original_name_when_rename_result_is_uncertain() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().fail_after_rename = true;
        let error = service
            .ensure(
                arg(&path),
                EnsureOptions {
                    recreate: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("rename result unavailable"));
        let fake = fake.borrow();
        assert_eq!(fake.container_name("id-1"), "dev");
        assert_eq!(fake.calls.last().unwrap(), "start id-1");
    }

    #[test]
    fn rejects_managed_names_shaped_like_full_runtime_ids() {
        let sandbox = Sandbox::new();
        let name = "aB".repeat(32);
        let path = sandbox.manifest("dev.yaml", &format!("Name: {name}\nImage: archlinux\n"));
        let (service, _) = service();
        let error = service.validate(arg(&path)).unwrap_err();
        assert!(error.to_string().contains("full Podman container ID"));
    }

    #[test]
    fn ensure_base_decision_on_exact_runtime_name() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        fake.borrow_mut().existence_alias = true;
        let plan = service.plan(arg(&path)).unwrap();
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a.action, Action::Create { .. }))
        );
        assert!(!plan.requires_force);
        let op = service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        assert_eq!(op.actions, ["create"]);
    }

    #[test]
    fn reconciliation_passes_stable_ids_to_package_and_backup_mutations() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\nPackages: [git]\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        std::fs::write(&path, "Image: ubuntu\nPackages: [git]\n").unwrap();
        service
            .ensure(
                arg(&path),
                EnsureOptions {
                    force: true,
                    ..EnsureOptions::default()
                },
            )
            .unwrap();
        let fake = fake.borrow();
        for expected in [
            "exec id-1 ",
            "stop id-1",
            "rename id-1 dev.backup-",
            "exec id-2 ",
            "rm id-1",
        ] {
            assert!(
                fake.calls.iter().any(|call| call.starts_with(expected)),
                "{expected}: {:?}",
                fake.calls
            );
        }
    }

    #[test]
    fn in_place_reconciliation_requires_ownership() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        std::fs::write(&path, "Image: archlinux\nPackages: [git]\n").unwrap();
        let store = ProjectStore::new(&path);
        let previous = store.load().unwrap().unwrap();
        for labels in [
            StringMap::new(),
            StringMap::from([(LABEL_MANAGED.into(), "true".into())]),
            StringMap::from([
                (LABEL_MANAGED.into(), "true".into()),
                (LABEL_PROJECT.into(), "other".into()),
            ]),
        ] {
            fake.borrow_mut().containers.insert("dev".into(), labels);
            fake.borrow_mut().calls.clear();
            assert!(
                service
                    .ensure(arg(&path), EnsureOptions::default())
                    .is_err()
            );
            assert!(fake.borrow().calls.is_empty());
            assert_eq!(store.load().unwrap().unwrap(), previous);
        }
    }

    #[test]
    fn refuses_foreign_containers() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        fake.borrow_mut()
            .containers
            .insert("dev".into(), StringMap::new());
        let force = EnsureOptions {
            force: true,
            ..EnsureOptions::default()
        };
        let error = service.ensure(arg(&path), force).unwrap_err();
        assert!(error.to_string().contains("unmanaged"), "{error}");
        let error = service
            .destroy(path.to_str().unwrap(), DEFAULT_LOCK_TIMEOUT)
            .unwrap_err();
        assert!(error.to_string().contains("unmanaged"));

        fake.borrow_mut().containers.insert(
            "dev".into(),
            StringMap::from([
                (LABEL_MANAGED.into(), "true".into()),
                (LABEL_PROJECT.into(), "other".into()),
            ]),
        );
        let error = service
            .exec(path.to_str().unwrap(), ExecRequest::new(vec!["id".into()]))
            .unwrap_err();
        assert!(error.to_string().contains("another ZariBox project"));
    }

    #[test]
    fn agent_package_sync_is_separate_from_user_commands() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: fedora\n  Packages: [git]\n  Run: [true]\nSecurity:\n  Network: slirp4netns\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let target = path.to_str().unwrap();
        service
            .exec(target, ExecRequest::new(vec!["true".into()]))
            .unwrap();
        service.export(target).unwrap();
        assert_eq!(fake.borrow().exec_users, [false, true, true, true]);
    }

    #[test]
    fn agent_ad_hoc_commands_disallow_root() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: alpine\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().calls.clear();
        let mut request = ExecRequest::new(vec!["true".into()]);
        request.as_root = true;
        let error = service.exec(path.to_str().unwrap(), request).unwrap_err();
        assert!(error.to_string().contains("root execution"));
        assert!(fake.borrow().calls.is_empty());
    }

    #[test]
    fn exec_uses_one_budget_for_engine_probes_start_and_command() {
        use crate::process::RunOptions;
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: alpine\n");
        let owner = state::project_id(&path);
        let id = "a".repeat(64);
        let log = Rc::new(RefCell::new(Vec::<(String, RunOptions)>::new()));
        let calls = Rc::clone(&log);
        let stall = Rc::new(std::cell::Cell::new(false));
        let stalled_start = Rc::clone(&stall);
        let backend = PodmanBackend::with_hooks(
            Box::new(move |args, options| {
                calls.borrow_mut().push((args[1].clone(), options));
                if args[1] == "start" && stalled_start.get() {
                    return Ok(Output {
                        exit_code: TIMEOUT_EXIT_CODE,
                        timed_out: true,
                        ..Output::default()
                    });
                }
                let stdout = match args[1].as_str() {
                    "ps" if args.iter().any(|arg| arg == "name=^dev$") => {
                        std::thread::sleep(Duration::from_millis(15));
                        id.clone()
                    }
                    "container" if args[4].contains(LABEL_MANAGED) => "true".into(),
                    "container" if args[4].contains(LABEL_PROJECT) => owner.clone(),
                    "container" if args[4].contains(LABEL_PROFILE) => {
                        Profile::Default.as_str().into()
                    }
                    "container" if args[4].contains(crate::engine::LABEL_DESKTOP_SESSION) => {
                        crate::config::DesktopSession::default()
                            .runtime_label()
                            .into()
                    }
                    "container" => "dev".into(),
                    _ => String::new(),
                };
                Ok(Output {
                    stdout,
                    ..Output::default()
                })
            }),
            Box::new(|_| panic!("exec must be non-interactive")),
            Box::new(std::collections::HashMap::from([(
                "XDG_RUNTIME_DIR".into(),
                sandbox.dir.path().join("unused").display().to_string(),
            )])),
            sandbox.dir.path().join("unused-x11"),
        );
        let service = Service {
            backend: Box::new(backend),
            runtime_lock_root: sandbox.dir.path().join("locks"),
        };
        let mut request = ExecRequest::new(vec!["true".into()]);
        request.as_root = true;
        request.timeout = Duration::from_secs(2);
        request.max_output = 17;
        let result = service
            .exec(path.to_str().unwrap(), request.clone())
            .unwrap();
        assert!(!result.timed_out);
        {
            let log = log.borrow();
            assert!(log.iter().any(|(stage, _)| stage == "start"));
            let budgets: Vec<_> = log
                .iter()
                .map(|(_, opts)| opts.timeout.expect("every subprocess needs a timeout"))
                .collect();
            assert!(budgets.windows(2).all(|pair| pair[0] >= pair[1]));
            assert!(budgets[0] - budgets[1] >= Duration::from_millis(15));
            assert_eq!(log.last().unwrap().1.max_output, Some(17));
        }
        log.borrow_mut().clear();
        stall.set(true);
        let result = service.exec(path.to_str().unwrap(), request).unwrap();
        assert!(result.timed_out);
        assert_eq!(result.exit_code, TIMEOUT_EXIT_CODE);
        assert_eq!(log.borrow().last().unwrap().0, "start");
        assert!(service.backend.container_id("dev").unwrap().is_some());
        assert_eq!(log.borrow().last().unwrap().1.timeout, None);
    }

    #[test]
    fn exec_deadline_includes_runtime_lock_wait() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: alpine\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().calls.clear();
        let lock =
            state::lock_runtime_name(&service.runtime_lock_root, "dev", Duration::ZERO).unwrap();
        let mut request = ExecRequest::new(vec!["true".into()]);
        request.timeout = Duration::from_millis(20);
        let result = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                drop(lock);
            });
            service.exec(path.to_str().unwrap(), request).unwrap()
        });
        assert!(result.timed_out);
        assert_eq!(result.exit_code, 124);
        assert!(fake.borrow().calls.is_empty());
    }

    #[test]
    fn exec_destroy_and_cleanup() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n  Workdir: /w\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let result = service
            .exec("agent", ExecRequest::new(vec!["id".into()]))
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(fake.borrow().calls.iter().any(|c| c == "exec id-1 id"));

        assert_eq!(service.cleanup().removed, ["agent"]);
        assert!(fake.borrow().containers.is_empty());
        assert!(service.list().unwrap().is_empty());
        let op = service
            .destroy(path.to_str().unwrap(), DEFAULT_LOCK_TIMEOUT)
            .unwrap();
        assert!(!op.changed);
    }

    #[test]
    fn destroy_waits_for_runtime_name_and_removes_by_id() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        let lock =
            state::lock_runtime_name(&service.runtime_lock_root, "dev", Duration::ZERO).unwrap();
        let error = service
            .destroy(path.to_str().unwrap(), Duration::ZERO)
            .unwrap_err();
        assert!(error.to_string().contains("runtime name lock"));
        assert!(fake.borrow().containers.contains_key("dev"));
        drop(lock);
        assert!(
            service
                .destroy(path.to_str().unwrap(), Duration::ZERO)
                .unwrap()
                .changed
        );
        assert_eq!(fake.borrow().calls.last().unwrap(), "rm id-1");
    }

    #[test]
    fn agent_mounts_must_stay_in_roots() {
        let sandbox = Sandbox::new();
        std::fs::create_dir(sandbox.dir.path().join("src")).unwrap();
        let body = |source: &str| {
            format!(
                "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nWorkspace:\n  Mounts:\n    - Source: {source}\n      Target: /w\n      Options: [nodev, nodev]\nRuntime:\n  Image: alpine\n"
            )
        };
        let path = sandbox.manifest("agent.yaml", &body("./src"));
        let manifest = service().0.load(arg(&path)).unwrap();
        let specs = mount_specs(&manifest).unwrap();
        assert_eq!(specs[0].options, "rw,nodev");
        assert!(specs[0].source.ends_with("src"));

        sandbox.manifest("agent.yaml", &body("/etc"));
        let error = service().0.load(arg(&path)).unwrap_err();
        assert!(error.to_string().contains("outside the allowed roots"));
        sandbox.manifest("agent.yaml", &body("./missing"));
        assert!(
            service()
                .0
                .load(arg(&path))
                .unwrap_err()
                .to_string()
                .contains("does not exist")
        );
    }

    #[test]
    fn export_fails_when_package_listing_fails() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\nPackages:\n  - git\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().fail_exec = true;
        assert!(service.export("dev").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Image: archlinux\nPackages:\n  - git\n"
        );
    }

    #[test]
    fn export_reads_a_running_legacy_devbox_but_will_not_start_a_stopped_one() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("dev.yaml", "Image: archlinux\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        {
            let mut state = fake.borrow_mut();
            state
                .containers
                .get_mut("dev")
                .unwrap()
                .remove(crate::engine::LABEL_DESKTOP_SESSION);
            state.installed = "vim 9.1\n".into();
            state.stopped = true;
            state.calls.clear();
        }
        let error = service.export("dev").unwrap_err();
        assert!(error.to_string().contains("previous release"), "{error:#}");
        assert!(fake.borrow().calls.is_empty());
        fake.borrow_mut().stopped = false; // Simulate a legacy box already running.
        assert_eq!(service.export("dev").unwrap(), ["vim"]);
        assert_eq!(fake.borrow().calls.len(), 1);
        assert!(fake.borrow().calls[0].starts_with("exec"));
    }

    #[test]
    fn export_merges_packages() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "dev.yaml",
            "Image: archlinux\nPackages:\n  - git\n  # keep\nRun:\n  - echo hi\n",
        );
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().installed = "git 2.0\nvim 9.1\nbase 3\n".into();
        assert_eq!(service.export("dev").unwrap(), ["base", "vim"]);
        assert!(
            fake.borrow()
                .calls
                .last()
                .unwrap()
                .starts_with("exec id-1 ")
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Image: archlinux\nPackages:\n  - base\n  - git\n  - vim\nRun:\n  - echo hi\n"
        );
        let status = service.status("dev").unwrap();
        assert!(status.install.is_empty());
        assert_eq!(status.applied_packages, ["base", "git", "vim"]);
    }

    #[test]
    fn cleanup_reports_stop_failure_without_removing_the_record() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("agent.yaml", "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n");
        let (service, fake) = service();
        service
            .ensure(arg(&path), EnsureOptions::default())
            .unwrap();
        fake.borrow_mut().fail_stop = true;
        let report = service.cleanup();
        assert!(report.removed.is_empty());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("stop failed"))
        );
        assert_eq!(fake.borrow().calls.last().unwrap(), "stop id-1");
        assert!(ProjectStore::new(&path).load().unwrap().is_some());
    }

    #[test]
    fn cleanup_removes_recorded_box_after_manifest_edits() {
        let sandbox = Sandbox::new();
        let body = "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n";
        let (service, fake) = service();
        for (name, edited) in [
            ("invalid", "invalid manifest"),
            ("renamed", "Name: different\nImage: archlinux\n"),
        ] {
            let path = sandbox.manifest(&format!("{name}.yaml"), body);
            service
                .ensure(arg(&path), EnsureOptions::default())
                .unwrap();
            std::fs::write(&path, edited).unwrap();
            let report = service.cleanup_in(sandbox.dir.path());
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.removed, [name]);
            assert!(!fake.borrow().containers.contains_key(name));
            assert!(ProjectStore::new(&path).load().unwrap().is_none());
        }
    }

    #[test]
    fn cleanup_rechecks_expiry_and_scope_after_discovery() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("agent.yaml", "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n");
        let (service, fake) = service();
        let store = ProjectStore::new(&path);
        for renew in [true, false] {
            service
                .ensure(arg(&path), EnsureOptions::default())
                .unwrap();
            let first = std::cell::Cell::new(true);
            let report = service.cleanup_where(Access::Cli, |record| {
                if first.replace(false) {
                    let _lock = store.lock(Duration::ZERO).unwrap();
                    let mut updated = store.load().unwrap().unwrap();
                    if renew {
                        updated.expires_at = None;
                    } else {
                        updated.security_profile = Profile::Default;
                    }
                    store.save(&mut updated).unwrap();
                }
                record.security_profile == Profile::Agent
            });
            assert!(report.removed.is_empty() && report.errors.is_empty());
            assert!(fake.borrow().containers.contains_key("agent"));
            assert!(store.load().unwrap().is_some());
        }
    }

    #[test]
    fn cleanup_in_only_touches_agentboxes_under_root() {
        let sandbox = Sandbox::new();
        let outside = tempfile::tempdir().unwrap();
        let inside = sandbox.manifest(
            "inside.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  Name: inside\n  TTL: 0\nRuntime:\n  Image: alpine\n",
        );
        let foreign = outside.path().join("foreign.yaml");
        std::fs::write(
            &foreign,
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  Name: foreign\n  TTL: 0\nRuntime:\n  Image: alpine\n",
        )
        .unwrap();
        let (service, fake) = service();
        service
            .ensure(arg(&inside), EnsureOptions::default())
            .unwrap();
        service
            .ensure(arg(&foreign), EnsureOptions::default())
            .unwrap();
        assert_eq!(service.cleanup_in(sandbox.dir.path()).removed, ["inside"]);
        assert!(!fake.borrow().containers.contains_key("inside"));
        assert!(fake.borrow().containers.contains_key("foreign"));
        assert_eq!(service.cleanup().removed, ["foreign"]);
    }
}
