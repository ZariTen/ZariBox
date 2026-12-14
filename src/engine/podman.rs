//! Podman runtime, ID checks, and container lifecycle.

use super::desktop::SessionHost;
use super::*;
use anyhow::Context;
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const CREATE_MAX_OUTPUT: usize = 1024 * 1024;

fn check(output: &Output, context: &str) -> Result<()> {
    if output.success() {
        return Ok(());
    }
    match output.stderr.trim() {
        "" => bail!("{context} failed (exit status {})", output.exit_code),
        stderr => bail!("{context} failed: {stderr}"),
    }
}

fn full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn runtime_id(id: &str) -> bool {
    full_id(id) && !id.bytes().any(|byte| byte.is_ascii_uppercase())
}

pub(crate) fn check_managed_name(name: &str) -> Result<()> {
    ensure!(
        !full_id(name),
        "managed container name cannot look like a full Podman container ID"
    );
    Ok(())
}

fn read_cidfile(path: &Path) -> Result<String> {
    let mut content = String::new();
    std::fs::File::open(path)
        .context("Podman did not write its create CID file")?
        .take(66)
        .read_to_string(&mut content)
        .context("cannot read Podman's create CID file")?;
    let id = content.strip_suffix('\n').unwrap_or(&content);
    ensure!(
        runtime_id(id),
        "Podman's create CID file did not contain a full container ID"
    );
    Ok(id.to_string())
}

fn run_interactive(args: &[String]) -> Result<i32> {
    use std::os::unix::process::ExitStatusExt;
    let (program, rest) = args.split_first().context("empty command")?;
    let status = std::process::Command::new(program)
        .args(rest)
        .status()
        .with_context(|| format!("failed to run {program}"))?;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1))
}

pub struct PodmanBackend {
    runner: Box<Runner>,
    interactive: Box<InteractiveRunner>,
    env: Box<dyn Env>,
    x11_dir: PathBuf,
    runtime_override: Option<bool>,
    #[cfg(test)]
    pub(super) user_override: Option<HostUser>,
    exec_deadline: Cell<Option<process::Deadline>>,
    home_cache: RefCell<HashMap<String, String>>,
    agent_cache: RefCell<HashMap<String, bool>>,
}

impl Default for PodmanBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PodmanBackend {
    pub fn new() -> Self {
        Self {
            runner: Box::new(process::run),
            interactive: Box::new(run_interactive),
            env: Box::new(SystemEnv),
            x11_dir: PathBuf::from(X11_SOCKET_DIR),
            runtime_override: None,
            #[cfg(test)]
            user_override: None,
            exec_deadline: Cell::new(None),
            home_cache: RefCell::default(),
            agent_cache: RefCell::default(),
        }
    }

    /// Backend with injected process runners and environment (for tests).
    pub fn with_hooks(
        runner: Box<Runner>,
        interactive: Box<InteractiveRunner>,
        env: Box<dyn Env>,
        x11_dir: PathBuf,
    ) -> Self {
        Self {
            runner,
            interactive,
            env,
            x11_dir,
            runtime_override: Some(true),
            ..Self::new()
        }
    }

    fn user(&self) -> HostUser {
        #[cfg(test)]
        if let Some(user) = &self.user_override {
            return user.clone();
        }
        HostUser::current(self.env.as_ref())
    }

    pub(super) fn session_host(&self) -> SessionHost<'_> {
        SessionHost {
            env: self.env.as_ref(),
            x11_dir: &self.x11_dir,
            uid: self.user().uid,
        }
    }

    fn host_home(&self) -> Option<String> {
        self.env
            .var_nonempty("HOME")
            .map(|home| home.trim_end_matches('/').to_string())
    }

    fn run_with(&self, args: &[String], mut options: RunOptions) -> Result<Output> {
        if let Some(deadline) = self.exec_deadline.get() {
            let remaining = deadline.remaining()?;
            options.timeout = Some(
                options
                    .timeout
                    .map_or(remaining, |limit| limit.min(remaining)),
            );
            // Limit preliminary runtime output independently of the command's cap.
            options.max_output.get_or_insert(CREATE_MAX_OUTPUT);
        }
        (self.runner)(args, options)
    }

    fn run(&self, args: &[String]) -> Result<Output> {
        let output = self.run_with(args, RunOptions::default())?;
        if output.timed_out {
            return Err(process::DeadlineExceeded.into());
        }
        Ok(output)
    }

    fn podman(&self, args: &[&str]) -> Result<Output> {
        let command: Vec<String> = std::iter::once("podman")
            .chain(args.iter().copied())
            .map(s)
            .collect();
        let output = self.run(&command)?;
        check(&output, &format!("podman {}", args[0]))?;
        Ok(output)
    }

    fn id_for_exact_name(&self, name: &str) -> Result<Option<String>> {
        // In the permitted name alphabet, only '.' is a regex metacharacter.
        ensure!(
            crate::config::is_name(name),
            "invalid container name {name:?}"
        );
        let filter = format!("name=^{}$", name.replace('.', r"\."));
        let output = self.podman(&[
            "ps",
            "--all",
            "--no-trunc",
            "--filter",
            &filter,
            "--format",
            "{{.ID}}",
        ])?;
        ensure!(
            !output.truncated,
            "incomplete Podman name lookup for '{name}'"
        );
        let id = output.stdout.trim();
        if id.is_empty() {
            return Ok(None);
        }
        ensure!(
            runtime_id(id),
            "Podman did not return exactly one full ID for '{name}'"
        );
        Ok(Some(id.to_owned()))
    }

    /// A positional reference can resolve an exact name before an ID. Check
    /// immediately before each use, not just at the service's ownership check.
    fn check_id_reference(&self, target: &str) -> Result<()> {
        if full_id(target) {
            ensure!(
                self.id_for_exact_name(target)?.is_none(),
                "ambiguous Podman reference: a container is named '{target}'"
            );
        }
        Ok(())
    }

    fn lifecycle(&self, verb: &str, options: &[&str], target: &str) -> Result<()> {
        let mut args = vec![verb];
        args.extend_from_slice(options);
        let filter;
        if full_id(target) {
            // Remote Podman may re-resolve even the filtered result as a name.
            self.check_id_reference(target)?;
            filter = format!("id=^{target}$");
            args.extend(["--filter", &filter]);
        } else {
            args.extend(["--", target]);
        }
        self.podman(&args).map(drop)
    }

    fn inspect(&self, name: &str, format: &str) -> Result<Option<String>> {
        if full_id(name) {
            self.check_id_reference(name)?;
            let output = self.podman(&["container", "inspect", "--format", format, "--", name])?;
            ensure!(!output.truncated, "incomplete Podman inspection for {name}");
            return Ok(Some(output.stdout.trim().to_string()));
        }
        let output = self.run(&[s("podman"), s("inspect"), s("--format"), s(format), s(name)])?;
        Ok(output.success().then(|| output.stdout.trim().to_string()))
    }

    fn container_home(&self, name: &str) -> Result<String> {
        if let Some(home) = self.home_cache.borrow().get(name) {
            return Ok(home.clone());
        }
        let home = self.label(name, LABEL_HOME)?.unwrap_or_default();
        self.home_cache.borrow_mut().insert(s(name), home.clone());
        Ok(home)
    }

    fn container_mounts(&self, name: &str) -> Result<Vec<(PathBuf, PathBuf)>> {
        let output = self.inspect(
            name,
            "{{range .Mounts}}{{.Source}}\t{{.Destination}}\n{{end}}",
        )?;
        Ok(output.map(|o| parse_mounts(&o)).unwrap_or_default())
    }

    fn is_agent(&self, name: &str, known: Option<bool>) -> Result<bool> {
        if let Some(agent) = known.or_else(|| self.agent_cache.borrow().get(name).copied()) {
            return Ok(agent);
        }
        let agent = self.label(name, LABEL_PROFILE)?.as_deref() == Some(Profile::Agent.as_str());
        self.agent_cache.borrow_mut().insert(s(name), agent);
        Ok(agent)
    }

    /// Start a container with current runtime policy and ensure a desktop machine id.
    pub fn start_with(&self, name: &str, agent: Option<bool>) -> Result<()> {
        if self.is_agent(name, agent)? {
            self.check_agent_host()?;
            // Older AgentBoxes may persist manifest environment variables in
            // their OCI config, which even a provisioning shell would inherit.
            ensure!(
                self.agent_start_policy_current(name)?,
                "AgentBox startup policy is outdated; rebuild with 'zaribox create --recreate'"
            );
            return self.lifecycle("start", &[], name);
        }
        ensure!(
            self.desktop_session(name)?.is_some(),
            "DevBox session policy is outdated; rebuild with 'zaribox create --recreate'"
        );
        self.lifecycle("start", &[], name)?;
        let output = self.root_shell(name, MACHINE_ID_SETUP)?;
        check(&output, &format!("initializing the machine id in '{name}'"))
    }

    pub(super) fn root_shell(&self, name: &str, script: &str) -> Result<Output> {
        self.check_id_reference(name)?;
        self.run(&[
            s("podman"),
            s("exec"),
            s("--user"),
            s("0"),
            s(name),
            s("sh"),
            s("-c"),
            s(script),
        ])
    }

    fn user_exists(&self, name: &str, uid: u32) -> Result<bool> {
        Ok(self
            .root_shell(name, &format!("getent passwd {uid}"))?
            .success())
    }

    fn setup_user_in_running_container(
        &self,
        name: &str,
        home_dir: &str,
        passwordless_sudo: bool,
    ) -> Result<()> {
        let script = user_setup_script(&self.user(), home_dir, passwordless_sudo);
        let output = self.root_shell(name, &script)?;
        check(&output, &format!("initializing the user inside '{name}'"))
    }
}

impl Backend for PodmanBackend {
    fn check_agent_host(&self) -> Result<()> {
        self.user().check_agent_identity()
    }

    fn runtime_present(&self) -> bool {
        self.runtime_override
            .unwrap_or_else(|| process::command_exists("podman"))
    }

    fn container_exists(&self, name: &str) -> Result<bool> {
        if !self.runtime_present() {
            return Ok(false);
        }
        let output = self.run(&[s("podman"), s("container"), s("exists"), s("--"), s(name)])?;
        if output.exit_code == 1 && !output.timed_out {
            return Ok(false);
        }
        check(&output, "podman container exists")?;
        Ok(true)
    }

    fn container_id(&self, name: &str) -> Result<Option<String>> {
        if !self.runtime_present() {
            return Ok(None);
        }
        self.id_for_exact_name(name)
    }

    fn create(&self, request: &CreateRequest<'_>) -> Result<String, CreateFailure> {
        let user = self.user();
        if request.policy.is_agent() {
            user.check_agent_identity()?;
        }
        let home_dir = request.home_dir.trim_end_matches('/');
        std::fs::create_dir_all(home_dir)
            .with_context(|| format!("cannot create home directory {home_dir}"))?;
        let host_home = self
            .host_home()
            .unwrap_or_else(|| format!("/home/{}", user.name));
        let host = CreateHost {
            user: &user,
            host_home: &host_home,
            rootless: user.uid != 0,
            env: self.env.as_ref(),
        };
        let request = CreateRequest {
            home_dir,
            ..*request
        };
        let scratch = tempfile::Builder::new()
            .prefix("zaribox-create-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .context("cannot create private scratch directory for Podman create")?;
        let cidfile = scratch.path().join("cid");
        let cidfile_arg = cidfile
            .to_str()
            .context("Podman CID file path is not UTF-8")?;
        let mut snapshot = None;
        let args = build_create_command(&request, &host, cidfile_arg, || {
            self.session_host()
                .create_args(request.policy.desktop_session, &mut snapshot)
        })?;
        let timeout = request.policy.timeout;
        let options = RunOptions {
            capture: true,
            timeout,
            max_output: timeout.map(|_| CREATE_MAX_OUTPUT),
        };
        let result =
            (self.runner)(&args, options).and_then(|output| check(&output, "podman create"));
        // Podman writes the CID file after creating the container. It can be
        // missing or incomplete even after creation (e.g. a write error or kill).
        let id = read_cidfile(&cidfile);
        if id.is_ok()
            && let Some(snapshot) = snapshot
        {
            // Podman needs the source at every start, including after a rollback.
            // The runtime directory normally gets removed at session teardown.
            let _ = snapshot.keep();
        }
        match (result, id) {
            (Ok(()), id) => Ok(id?),
            (Err(error), Ok(id)) => Err(CreateFailure {
                error,
                created_id: Some(id),
            }),
            (Err(error), Err(_)) => Err(error.into()),
        }
    }

    fn initialize(&self, id: &str, request: &CreateRequest<'_>) -> Result<()> {
        let agent = request.policy.is_agent();
        self.agent_cache.borrow_mut().insert(s(id), agent);
        self.start_with(id, Some(agent))?;
        if !(agent && request.policy.read_only_root) {
            self.setup_user_in_running_container(
                id,
                request.home_dir.trim_end_matches('/'),
                !agent,
            )?;
        }
        Ok(())
    }

    fn with_exec_deadline(
        &self,
        deadline: process::Deadline,
        operation: &mut dyn FnMut() -> Result<Output>,
    ) -> Result<Output> {
        struct Restore<'a>(
            &'a Cell<Option<process::Deadline>>,
            Option<process::Deadline>,
        );
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _restore = Restore(
            &self.exec_deadline,
            self.exec_deadline.replace(Some(deadline)),
        );
        operation()
    }

    fn exec(&self, name: &str, command: &[String], options: &ExecOptions) -> Result<Output> {
        let agent = self.is_agent(name, options.agent)?;
        if !options.running_only {
            self.start_with(name, Some(agent))?;
        }
        let user = self.user();
        let user_args = if options.as_user {
            user.exec_args(&self.container_home(name)?)
        } else {
            vec![s("--user"), s("0")]
        };
        let env = options.effective_env(user.uid);
        let args = ExecCommand {
            name,
            command,
            user_args,
            workdir: options.workdir.as_deref(),
            env: env.as_ref(),
            interactive: false,
        }
        .build()?;
        self.check_id_reference(name)?;
        let output = self.run_with(
            &args,
            RunOptions {
                capture: true,
                timeout: options.timeout,
                max_output: options.max_output,
            },
        )?;
        if options.check {
            check(&output, "podman exec")?;
        }
        Ok(output)
    }

    fn enter(&self, name: &str, runtime_env: &StringMap) -> Result<i32> {
        let shell = self
            .env
            .var_nonempty("SHELL")
            .unwrap_or_else(|| s("/bin/sh"));
        let preferred = Path::new(&shell)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| s("sh"));
        let user = self.user();
        let mut home_dir = self.container_home(name)?;
        if home_dir.is_empty() {
            home_dir = self.host_home().unwrap_or_else(|| s("/"));
        }
        self.start_with(name, None)?;
        if !self.user_exists(name, user.uid)? {
            let agent = self.is_agent(name, None)?;
            self.setup_user_in_running_container(name, &home_dir, !agent)?;
        }
        let cwd = std::env::current_dir().context("cannot determine the current directory")?;
        let workdir = mounted_workdir(&cwd, &self.container_mounts(name)?);
        let command = [s("sh"), s("-lc"), login_shell_command(&preferred)];
        let env = (user.uid != 0).then(|| user_runtime_env(runtime_env));
        let args = ExecCommand {
            name,
            command: &command,
            user_args: user.exec_args(&home_dir),
            workdir: workdir.as_deref(),
            env: env.as_ref(),
            interactive: true,
        }
        .build()?;
        self.check_id_reference(name)?;
        (self.interactive)(&args)
    }

    fn post_install(&self, name: &str, home_dir: &str) -> Result<()> {
        let user = self.user();
        let target = home_dir.trim_end_matches('/');
        if target.is_empty() || Some(target) == self.host_home().as_deref() || user.uid != 0 {
            return Ok(());
        }
        let script = format!("chown {}:{} {}", user.uid, user.gid, quote(target));
        self.root_shell(name, &script)?;
        Ok(())
    }

    fn start(&self, name: &str) -> Result<()> {
        self.start_with(name, None)
    }

    fn stop(&self, name: &str) -> Result<()> {
        self.lifecycle("stop", &[], name)
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.lifecycle("rm", &["--force"], name)
    }

    fn rename(&self, name: &str, new_name: &str) -> Result<()> {
        check_managed_name(new_name)?;
        self.check_id_reference(name)?;
        self.podman(&["rename", "--", name, new_name])?;
        let home = self.home_cache.borrow_mut().remove(name);
        if let Some(home) = home {
            self.home_cache.borrow_mut().insert(s(new_name), home);
        }
        let agent = self.agent_cache.borrow_mut().remove(name);
        if let Some(agent) = agent {
            self.agent_cache.borrow_mut().insert(s(new_name), agent);
        }
        Ok(())
    }

    fn label(&self, name: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .inspect(name, &format!("{{{{ index .Config.Labels \"{key}\" }}}}"))?
            .filter(|value| !value.is_empty() && value != "<no value>"))
    }

    fn image_digest(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .inspect(name, "{{.ImageDigest}}")?
            .filter(|v| !v.is_empty()))
    }

    fn is_running(&self, name: &str) -> Result<bool> {
        Ok(self
            .inspect(name, "{{.State.Running}}")?
            .is_some_and(|state| state.eq_ignore_ascii_case("true")))
    }
}
