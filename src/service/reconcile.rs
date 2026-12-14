//! Apply a verified plan and restore the previous container on failure.

use super::*;
use crate::engine::{CreateRequest, ExecOptions};
use crate::logging;
use crate::pkgmgr::{self, PackageManager};
use crate::state::IdentityFields;
use std::os::unix::fs::PermissionsExt;

const PROVISION_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const DEFAULT_PROVISION_TIMEOUT: Duration = Duration::from_secs(900);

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

impl Service {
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
