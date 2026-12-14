//! Run commands, export packages, list boxes, and remove managed runtimes.

use super::*;
use crate::engine::ExecOptions;
use crate::logging;
use crate::pkgmgr::{self, PackageManager};
use crate::process::{Deadline, DeadlineExceeded, Output, TIMEOUT_EXIT_CODE};
use std::collections::BTreeSet;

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

impl Service {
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

    /// Like [`Self::cleanup`], but scoped to AgentBoxes under an already canonical root.
    pub fn cleanup_in(&self, root: &Path) -> CleanupReport {
        self.cleanup_where(Access::AgentOnly, |record| {
            Self::agent_record_in(record, root)
        })
    }

    pub(super) fn cleanup_where(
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
