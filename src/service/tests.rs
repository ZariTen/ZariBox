use crate::engine::{CreateRequest, ExecOptions};
use crate::process::{Deadline, Output, TIMEOUT_EXIT_CODE};

use super::*;
use crate::engine::{CreateFailure, LABEL_PROFILE};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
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
                "container" if args[4].contains(LABEL_PROFILE) => Profile::Default.as_str().into(),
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
    let lock = state::lock_runtime_name(&service.runtime_lock_root, "dev", Duration::ZERO).unwrap();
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
    let lock = state::lock_runtime_name(&service.runtime_lock_root, "dev", Duration::ZERO).unwrap();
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
