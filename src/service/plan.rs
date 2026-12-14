//! Inspect the current runtime and compute status and proposed changes.

use super::*;
use crate::state::IdentityFields;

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

impl Service {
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

    pub(super) fn plan_manifest(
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
}
