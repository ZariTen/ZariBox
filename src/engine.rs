//! Container engine layer: builds and runs every `podman` invocation.
//!
//! Argument construction lives in pure functions so the exact command lines
//! can be unit-tested; [`PodmanBackend`] wires them to real processes. The
//! process runners, environment, and X11 socket directory are injectable so
//! tests can observe generated commands without a container runtime.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Display;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::config::{Network, Profile, Resources, StringMap};
use crate::paths;
use crate::process::{self, Output, RunOptions};

pub const X11_SOCKET_DIR: &str = "/tmp/.X11-unix";
const RUNTIME_DIR_ROOT: &str = "/run/user";
const HOST_DEVICES: &[&str] = &["/dev/dri", "/dev/kfd"];
const CREATE_MAX_OUTPUT: usize = 1024 * 1024;
const CONTAINER_XAUTHORITY: &str = "/tmp/.container_xauth";

pub const LABEL_MANAGED: &str = "io.zaribox.managed";
pub const LABEL_HOME: &str = "io.zaribox.home";
pub const LABEL_PROFILE: &str = "io.zaribox.security-profile";
pub const LABEL_PROJECT: &str = "io.zaribox.project-id";
pub(crate) const LABEL_AGENT_START_POLICY: &str = "io.zaribox.agent-start-policy";
pub(crate) const AGENT_START_POLICY: &str = "keep-id-user-env-v1";
const RESERVED_LABELS: &[&str] = &[
    LABEL_MANAGED,
    LABEL_HOME,
    LABEL_PROFILE,
    LABEL_AGENT_START_POLICY,
];

// ---------------------------------------------------------------------------
// Environment abstraction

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

// ---------------------------------------------------------------------------
// Argument helpers

fn s(value: impl Into<String>) -> String {
    value.into()
}

pub fn volume_args(source: impl Display, target: impl Display, options: &str) -> [String; 2] {
    [s("--volume"), format!("{source}:{target}:{options}")]
}

pub fn env_args<'a>(env: impl IntoIterator<Item = (&'a String, &'a String)>) -> Vec<String> {
    env.into_iter()
        .flat_map(|(key, value)| [s("--env"), format!("{key}={value}")])
        .collect()
}

pub fn identity_env_args(user: &str, home_dir: &str) -> Vec<String> {
    vec![
        s("--env"),
        format!("USER={user}"),
        s("--env"),
        format!("LOGNAME={user}"),
        s("--env"),
        format!("HOME={home_dir}"),
    ]
}

fn user_runtime_env(env: &StringMap) -> StringMap {
    // Manifest defaults must not replace the mirrored user's identity.
    env.iter()
        .filter(|(key, _)| !matches!(key.as_str(), "HOME" | "USER" | "LOGNAME"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Host user identity mirrored into containers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUser {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
}

impl HostUser {
    pub fn current(env: &dyn Env) -> Self {
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let name = env.var_nonempty("USER").unwrap_or_else(|| uid.to_string());
        Self { uid, gid, name }
    }

    pub fn exec_args(&self, home_dir: &str) -> Vec<String> {
        let mut args = vec![s("--user"), format!("{}:{}", self.uid, self.gid)];
        args.extend(identity_env_args(&self.name, home_dir));
        args
    }

    fn check_agent_identity(&self) -> Result<()> {
        ensure!(
            self.uid != 0 && self.gid != 0,
            "AgentBox requires a non-root host user and group"
        );
        Ok(())
    }
}

/// `podman exec` invocation; options must precede the container name.
#[derive(Debug, Default)]
pub struct ExecCommand<'a> {
    pub name: &'a str,
    pub command: &'a [String],
    pub user_args: Vec<String>,
    pub workdir: Option<&'a str>,
    pub env: Option<&'a StringMap>,
    pub graphics_env: Vec<String>,
    pub interactive: bool,
}

impl ExecCommand<'_> {
    pub fn build(&self) -> Result<Vec<String>> {
        let mut args = vec![s("podman"), s("exec")];
        if self.interactive {
            args.push(s("-it"));
        }
        args.extend_from_slice(&self.user_args);
        if let Some(workdir) = self.workdir.filter(|w| !w.is_empty()) {
            ensure!(
                workdir.starts_with('/'),
                "container workdir must be an absolute path"
            );
            args.extend([s("--workdir"), s(workdir)]);
        }
        if let Some(env) = self.env {
            args.extend(env_args(env));
        }
        args.extend_from_slice(&self.graphics_env);
        args.push(s(self.name));
        args.extend_from_slice(self.command);
        Ok(args)
    }
}

pub fn login_shell_command(preferred_shell: &str) -> String {
    let shell = shlex::try_quote(preferred_shell)
        .map(|q| q.into_owned())
        .unwrap_or_else(|_| s("sh"));
    format!(
        "if command -v {shell} >/dev/null 2>&1; then exec {shell} -l; \
         elif command -v bash >/dev/null 2>&1; then exec bash -l; else exec sh -l; fi"
    )
}

/// Add the optional SELinux relabel flag to a Podman mount.
pub fn mount_options(env: &dyn Env, options: &str) -> String {
    if env.var("ZARIBOX_PODMAN_RELABEL").as_deref() == Some("1") {
        format!("{options},z")
    } else {
        options.to_string()
    }
}

/// Parse `source<TAB>destination` lines from `podman inspect`.
pub fn parse_mounts(output: &str) -> Vec<(PathBuf, PathBuf)> {
    output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(source, destination)| (PathBuf::from(source), PathBuf::from(destination)))
        .filter(|(source, destination)| source.is_absolute() && destination.is_absolute())
        .collect()
}

/// Translate a host directory through the most specific bind mount.
pub fn mounted_workdir(host_dir: &Path, mounts: &[(PathBuf, PathBuf)]) -> Option<String> {
    let host_dir = paths::canonical(host_dir);
    mounts
        .iter()
        .filter_map(|(source, destination)| {
            let source = paths::canonical(source);
            let relative = host_dir.strip_prefix(&source).ok()?;
            Some((source.components().count(), destination.join(relative)))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, dir)| {
            let text = dir.to_string_lossy().into_owned();
            match text.trim_end_matches('/') {
                "" => s("/"),
                trimmed => s(trimmed),
            }
        })
}

pub const MACHINE_ID_SETUP: &str = "\
if [ ! -s /etc/machine-id ]; then
    if command -v systemd-machine-id-setup >/dev/null 2>&1; then
        systemd-machine-id-setup >/dev/null 2>&1 || true
    fi
    if [ ! -s /etc/machine-id ] && [ -r /proc/sys/kernel/random/uuid ]; then
        tr -d '-' < /proc/sys/kernel/random/uuid > /etc/machine-id 2>/dev/null || true
    fi
fi
";

fn quote(text: &str) -> String {
    shlex::try_quote(text)
        .map(|q| q.into_owned())
        .unwrap_or_else(|_| format!("'{}'", text.replace('\0', "")))
}

pub fn user_setup_script(user: &HostUser, home_dir: &str, passwordless_sudo: bool) -> String {
    let HostUser { uid, gid, name } = user;
    let name = quote(name);
    let home = quote(home_dir);
    let mut script = format!(
        "getent group {gid} >/dev/null 2>&1 ||
    groupadd -g {gid} {name} 2>/dev/null ||
    addgroup -g {gid} {name}
getent passwd {uid} >/dev/null 2>&1 ||
    useradd -M -d {home} -u {uid} -g {gid} {name} 2>/dev/null ||
    adduser -H -h {home} -u {uid} -G {name} -D {name}
"
    );
    if passwordless_sudo {
        script.push_str(&format!(
            "mkdir -p /etc/sudoers.d
printf '%s ALL=(ALL:ALL) NOPASSWD:ALL\\n' {name} > /etc/sudoers.d/90-zaribox-user
chmod 0440 /etc/sudoers.d/90-zaribox-user
"
        ));
    }
    script
}

// ---------------------------------------------------------------------------
// Graphics / desktop session integration

/// Host locations consulted for display, audio, and D-Bus forwarding.
pub struct GraphicsHost<'a> {
    pub env: &'a dyn Env,
    pub x11_dir: &'a Path,
    pub uid: u32,
}

impl GraphicsHost<'_> {
    fn runtime_directory(&self) -> Option<PathBuf> {
        let dir = match self.env.var_nonempty("XDG_RUNTIME_DIR") {
            Some(configured) => paths::expand(configured.trim()),
            None => Path::new(RUNTIME_DIR_ROOT).join(self.uid.to_string()),
        };
        dir.is_dir().then_some(dir)
    }

    fn only_socket(dir: &Path, matches: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let sockets: Vec<PathBuf> = paths::list_dir(dir, matches)
            .into_iter()
            .filter(|p| paths::is_socket(p))
            .collect();
        match <[PathBuf; 1]>::try_from(sockets) {
            Ok([only]) => Some(only),
            Err(_) => None,
        }
    }

    fn display(&self) -> Option<String> {
        if let Some(display) = self.env.var_nonempty("DISPLAY") {
            return Some(display.trim().to_string());
        }
        let socket = Self::only_socket(self.x11_dir, |name| {
            name.strip_prefix('X')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })?;
        Some(format!(":{}", &socket.file_name()?.to_string_lossy()[1..]))
    }

    fn wayland_display(&self, runtime_dir: Option<&Path>) -> Option<String> {
        if let Some(configured) = self.env.var_nonempty("WAYLAND_DISPLAY") {
            let configured = configured.trim().to_string();
            let socket = paths::expand(&configured);
            let socket = if socket.is_absolute() {
                socket
            } else {
                runtime_dir?.join(socket)
            };
            return paths::is_socket(socket).then_some(configured);
        }
        let socket = Self::only_socket(runtime_dir?, |name| name.starts_with("wayland-"))?;
        Some(socket.file_name()?.to_string_lossy().into_owned())
    }

    fn config_dir(&self) -> PathBuf {
        match self.env.var_nonempty("XDG_CONFIG_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => self
                .env
                .var_nonempty("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(paths::home_dir)
                .join(".config"),
        }
    }

    pub fn host_xauthority(&self) -> Option<PathBuf> {
        let path = match self.env.var_nonempty("XAUTHORITY") {
            Some(path) => paths::expand(&path),
            None => PathBuf::from(self.env.var_nonempty("HOME")?).join(".Xauthority"),
        };
        path.is_file().then_some(path)
    }

    /// Per-container copy of the X authority cookie, mounted read-only.
    pub fn xauthority_path(&self, name: &str) -> PathBuf {
        self.config_dir().join("zaribox").join(name).join("xauth")
    }

    fn copy_xauthority(source: &Path, target: &Path) -> Result<()> {
        (|| -> std::io::Result<()> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, std::fs::read(source)?)?;
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600))
        })()
        .with_context(|| format!("cannot copy Xauthority file {}", source.display()))
    }

    pub fn persist_xauthority(&self, name: &str) -> Result<Option<PathBuf>> {
        let Some(source) = self.host_xauthority() else {
            return Ok(None);
        };
        let target = self.xauthority_path(name);
        Self::copy_xauthority(&source, &target)?;
        Ok(Some(target))
    }

    /// Refresh a persisted cookie so a new X session keeps working.
    pub fn refresh_xauthority(&self, name: &str) -> Result<()> {
        let target = self.xauthority_path(name);
        match self.host_xauthority() {
            Some(source)
                if target.is_file() && paths::canonical(&source) != paths::canonical(&target) =>
            {
                Self::copy_xauthority(&source, &target)
            }
            _ => Ok(()),
        }
    }

    /// Display environment forwarded to `podman exec`.
    pub fn exec_env(&self) -> Vec<String> {
        let runtime_dir = self.runtime_directory();
        let display = self.display().unwrap_or_default();
        let wayland = self
            .wayland_display(runtime_dir.as_deref())
            .unwrap_or_default();
        let session = self
            .env
            .var_nonempty("XDG_SESSION_TYPE")
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| {
                if !wayland.is_empty() {
                    s("wayland")
                } else if !display.is_empty() {
                    s("x11")
                } else {
                    String::new()
                }
            });
        let mut args = env_args(&StringMap::from([
            (s("DISPLAY"), display),
            (s("WAYLAND_DISPLAY"), wayland),
            (s("XDG_SESSION_TYPE"), session),
        ]));
        if let Some(dir) = runtime_dir {
            args.extend([s("--env"), format!("XDG_RUNTIME_DIR={}", dir.display())]);
        }
        args
    }

    /// Graphics, audio, and session flags for `podman create`.
    pub fn create_args(&self, name: &str) -> Result<Vec<String>> {
        let mut args = Vec::new();
        let rw_rslave = mount_options(self.env, "rw,rslave");
        let ro_rslave = mount_options(self.env, "ro,rslave");
        if self.display().is_some() {
            if self.x11_dir.is_dir() {
                let dir = self.x11_dir.display();
                args.extend(volume_args(&dir, &dir, &ro_rslave));
            }
            if let Some(xauth) = self.persist_xauthority(name)? {
                args.extend([s("--env"), format!("XAUTHORITY={CONTAINER_XAUTHORITY}")]);
                args.extend(volume_args(
                    xauth.display(),
                    CONTAINER_XAUTHORITY,
                    &mount_options(self.env, "ro"),
                ));
            }
        }
        if let Some(runtime_dir) = self.runtime_directory() {
            let dir = runtime_dir.display();
            args.extend([s("--env"), format!("XDG_RUNTIME_DIR={dir}")]);
            args.extend(volume_args(&dir, &dir, &rw_rslave));
            let bus = runtime_dir.join("bus");
            if paths::is_socket(&bus) {
                args.extend([
                    s("--env"),
                    format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}", bus.display()),
                ]);
            } else if let Some(address) = self.env.var_nonempty("DBUS_SESSION_BUS_ADDRESS") {
                args.extend([s("--env"), format!("DBUS_SESSION_BUS_ADDRESS={address}")]);
            }
            let pulse = runtime_dir.join("pulse");
            if pulse.is_dir() {
                let pulse_dir = pulse.display();
                args.extend(volume_args(&pulse_dir, &pulse_dir, &rw_rslave));
                if let Some(server) = self.env.var_nonempty("PULSE_SERVER") {
                    args.extend([s("--env"), format!("PULSE_SERVER={server}")]);
                } else if paths::is_socket(pulse.join("native")) {
                    args.extend([s("--env"), format!("PULSE_SERVER=unix:{pulse_dir}/native")]);
                }
            }
        }
        for device in HOST_DEVICES.iter().filter(|d| Path::new(d).exists()) {
            args.extend([s("--device"), s(*device)]);
        }
        if Path::new("/etc/localtime").exists() {
            args.extend(volume_args("/etc/localtime", "/etc/localtime", "ro"));
        }
        Ok(args)
    }
}

// ---------------------------------------------------------------------------
// Create policy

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

/// Assemble the full `podman create` command line.
pub fn build_create_command(
    request: &CreateRequest<'_>,
    host: &CreateHost<'_>,
    cidfile: &str,
    graphics: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    let CreateRequest {
        name,
        image,
        home_dir,
        home_mount,
        policy,
    } = *request;
    check_managed_name(name)?;
    policy.validate()?;
    let agent = policy.is_agent();
    if agent {
        host.user.check_agent_identity()?;
        ensure!(host.rootless, "AgentBox requires rootless Podman");
    }
    let mut args = vec![
        s("podman"),
        s("create"),
        s("--cidfile"),
        s(cidfile),
        s("--name"),
        s(name),
        s("--hostname"),
        s(name),
        s("--label"),
        format!("{LABEL_MANAGED}=true"),
        s("--label"),
        format!("{LABEL_HOME}={home_dir}"),
        s("--label"),
        format!("{LABEL_PROFILE}={}", policy.profile.as_str()),
        s("--network"),
        s(policy.network.as_str()),
        s("--ipc"),
        s(if agent { "private" } else { "host" }),
    ];
    args.extend(identity_env_args(&host.user.name, home_dir));
    args.extend([
        s("--workdir"),
        policy.workdir.clone().unwrap_or_else(|| s(home_dir)),
    ]);
    args.extend(volume_args(
        home_dir,
        home_dir,
        &mount_options(host.env, "rslave"),
    ));
    if agent {
        args.extend([
            s("--cap-drop"),
            s("all"),
            s("--security-opt"),
            s("no-new-privileges"),
            s("--label"),
            format!("{LABEL_AGENT_START_POLICY}={AGENT_START_POLICY}"),
        ]);
    } else {
        args.extend([s("--security-opt"), s("label=disable")]);
    }
    if policy.read_only_root {
        args.push(s("--read-only"));
    }
    for tmpfs in &policy.writable_tmpfs {
        args.extend([s("--tmpfs"), tmpfs.clone()]);
    }
    let Resources {
        cpus,
        memory,
        pids_limit,
    } = &policy.resources;
    if let Some(cpus) = cpus {
        args.extend([s("--cpus"), cpus.to_string()]);
    }
    if let Some(memory) = memory {
        args.extend([s("--memory"), memory.clone()]);
    }
    if let Some(pids) = pids_limit {
        args.extend([s("--pids-limit"), pids.to_string()]);
    }
    for mount in &policy.mounts {
        args.extend(volume_args(
            mount.source.display(),
            &mount.target,
            &mount_options(host.env, &mount.options),
        ));
    }
    for (key, value) in &policy.labels {
        args.extend([s("--label"), format!("{key}={value}")]);
    }
    if home_mount && host.host_home != home_dir {
        let home = host.host_home;
        args.extend(volume_args(home, home, &mount_options(host.env, "rw")));
    }
    if host.rootless {
        args.extend([s("--userns"), s("keep-id")]);
    }
    if agent {
        args.extend([s("--user"), format!("{}:{}", host.user.uid, host.user.gid)]);
    }
    if let Some(term) = host.env.var_nonempty("TERM") {
        args.extend([s("--env"), format!("TERM={term}")]);
    }
    if !agent {
        args.extend(graphics()?);
    }
    args.extend(policy.extra_flags.iter().cloned());
    args.extend([s(image), s("sleep"), s("infinity")]);
    Ok(args)
}

// ---------------------------------------------------------------------------
// Backend

#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// Run as the mirrored host user instead of root.
    pub as_user: bool,
    /// Fail on a non-zero exit status.
    pub check: bool,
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
    fn image_digest(&self, name: &str) -> Result<Option<String>>;
    fn is_running(&self, name: &str) -> Result<bool>;
}

pub type Runner = dyn Fn(&[String], RunOptions) -> Result<Output>;
pub type InteractiveRunner = dyn Fn(&[String]) -> Result<i32>;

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
    user_override: Option<HostUser>,
    runtime_seen: Cell<Option<bool>>,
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
            runtime_seen: Cell::new(None),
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

    fn graphics(&self) -> GraphicsHost<'_> {
        GraphicsHost {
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

    /// Start the container (refreshing X credentials) and ensure a machine id.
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
        // Graphics files are keyed by runtime name, not the ID used for Podman mutations.
        let runtime_name = if full_id(name) {
            self.inspect(name, "{{.Name}}")?
                .context("Podman did not return the container name")?
                .trim_start_matches('/')
                .to_owned()
        } else {
            name.to_owned()
        };
        self.graphics().refresh_xauthority(&runtime_name)?;
        self.lifecycle("start", &[], name)?;
        let output = self.root_shell(name, MACHINE_ID_SETUP)?;
        check(&output, &format!("initializing the machine id in '{name}'"))
    }

    fn root_shell(&self, name: &str, script: &str) -> Result<Output> {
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

    fn ensure_user(&self, name: &str, home_dir: &str, passwordless_sudo: bool) -> Result<()> {
        self.start_with(name, None)?;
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
        if let Some(present) = self.runtime_override {
            return present;
        }
        *self
            .runtime_seen
            .get()
            .get_or_insert_with(|| process::command_exists("podman"))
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
        let args = build_create_command(&request, &host, cidfile_arg, || {
            self.graphics().create_args(request.name)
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
            self.ensure_user(id, request.home_dir.trim_end_matches('/'), !agent)?;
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
        self.start_with(name, Some(agent))?;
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
            graphics_env: if agent {
                Vec::new()
            } else {
                self.graphics().exec_env()
            },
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
            self.ensure_user(name, &home_dir, !agent)?;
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
            graphics_env: self.graphics().exec_env(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::rc::Rc;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    type Log = Rc<RefCell<Vec<Vec<String>>>>;

    struct Harness {
        backend: PodmanBackend,
        log: Log,
        interactive: Log,
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Harness {
        fn new(env: &[(&str, &str)], respond: impl Fn(&[String]) -> Output + 'static) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let log: Log = Rc::default();
            let interactive: Log = Rc::default();
            let (runner_log, interactive_log) = (Rc::clone(&log), Rc::clone(&interactive));
            let mut vars: HashMap<String, String> = HashMap::from([
                (s("USER"), s("tester")),
                (s("HOME"), root.join("host-home").display().to_string()),
                (
                    s("XDG_CONFIG_HOME"),
                    root.join("config").display().to_string(),
                ),
                (
                    s("XDG_RUNTIME_DIR"),
                    root.join("missing").display().to_string(),
                ),
            ]);
            for (key, value) in env {
                vars.insert(
                    s(*key),
                    value.replace("{root}", &root.display().to_string()),
                );
            }
            let mut backend = PodmanBackend::with_hooks(
                Box::new(move |args, _| {
                    runner_log.borrow_mut().push(args.to_vec());
                    Ok(respond(args))
                }),
                Box::new(move |args| {
                    interactive_log.borrow_mut().push(args.to_vec());
                    Ok(0)
                }),
                Box::new(vars),
                root.join("x11"),
            );
            backend.user_override = Some(HostUser {
                uid: 1000,
                gid: 1000,
                name: s("tester"),
            });
            Self {
                backend,
                log,
                interactive,
                _dir: dir,
                root,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.join(rel)
        }

        fn find(&self, prefix: &[&str]) -> Vec<String> {
            self.log
                .borrow()
                .iter()
                .find(|c| c.starts_with(&v(prefix)))
                .cloned()
                .expect("command recorded")
        }
    }

    fn start_policy_response(args: &[String]) -> Option<&'static str> {
        args.iter()
            .any(|arg| arg.contains(LABEL_AGENT_START_POLICY))
            .then_some(AGENT_START_POLICY)
    }

    const CREATED_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn create_response(args: &[String]) -> Output {
        let stdout = match args[1].as_str() {
            "create" => {
                std::fs::write(after(args, "--cidfile"), CREATED_ID).unwrap();
                ""
            }
            "container" => start_policy_response(args).unwrap_or("box"),
            _ => "",
        };
        Output {
            stdout: stdout.into(),
            ..Output::default()
        }
    }

    fn volumes(args: &[String]) -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == "--volume")
            .map(|w| w[1].clone())
            .collect()
    }

    fn after(args: &[String], flag: &str) -> String {
        args[args.iter().position(|a| a == flag).unwrap() + 1].clone()
    }

    #[test]
    fn exec_command_ordering() {
        let env = StringMap::from([(s("FOO"), s("bar"))]);
        let command = v(&["sh", "-c", "echo hi"]);
        let args = ExecCommand {
            name: "box",
            command: &command,
            user_args: v(&["--user", "1000:1000"]),
            workdir: Some("/work"),
            env: Some(&env),
            graphics_env: v(&["--env", "DISPLAY=:0"]),
            interactive: true,
        }
        .build()
        .unwrap();
        assert_eq!(
            args,
            v(&[
                "podman",
                "exec",
                "-it",
                "--user",
                "1000:1000",
                "--workdir",
                "/work",
                "--env",
                "FOO=bar",
                "--env",
                "DISPLAY=:0",
                "box",
                "sh",
                "-c",
                "echo hi"
            ])
        );
        let relative = ExecCommand {
            name: "box",
            command: &command,
            workdir: Some("rel"),
            ..ExecCommand::default()
        };
        assert!(relative.build().is_err());
    }

    #[test]
    fn login_shell_falls_back() {
        assert!(login_shell_command("zsh").starts_with("if command -v zsh >/dev/null 2>&1"));
        assert!(login_shell_command("evil; rm -rf /").contains("command -v 'evil; rm -rf /' "));
        let script = login_shell_command("zaribox-missing-shell").replace(" -l", " -c 'exit 7'");
        let status = std::process::Command::new("sh")
            .args(["-c", &script])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(7));
    }

    #[test]
    fn user_setup_script_is_valid_shell() {
        let user = HostUser {
            uid: 1000,
            gid: 1000,
            name: s("zari"),
        };
        let script = user_setup_script(&user, "/home/zari box", true);
        assert!(script.contains("useradd -M -d '/home/zari box' -u 1000 -g 1000 zari"));
        assert!(script.contains("NOPASSWD"));
        assert!(!user_setup_script(&user, "/h", false).contains("sudoers"));
        let status = std::process::Command::new("sh")
            .args(["-n", "-c", &script])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn runtime_name_lookup_does_not_accept_an_id_alias() {
        let h = Harness::new(&[], |args| {
            let stdout = match args[1].as_str() {
                "ps" if after(args, "--filter") == r"name=^box\.dev$" => CREATED_ID,
                "ps" => "",
                _ => panic!("name lookup must not pass names as positional Podman references"),
            };
            Output {
                stdout: stdout.into(),
                ..Output::default()
            }
        });
        assert_eq!(
            h.backend.container_id("box.dev").unwrap().as_deref(),
            Some(CREATED_ID)
        );
        assert_eq!(h.backend.container_id("0123456789ab").unwrap(), None);
    }

    #[test]
    fn stable_id_lifecycle_uses_anchored_selectors() {
        let h = Harness::new(&[], |args| Output {
            stdout: start_policy_response(args)
                .unwrap_or_else(|| if args[1] == "ps" { "" } else { CREATED_ID })
                .into(),
            ..Output::default()
        });
        h.backend.start_with(CREATED_ID, Some(true)).unwrap();
        h.backend.stop(CREATED_ID).unwrap();
        h.backend.remove(CREATED_ID).unwrap();
        let filter = format!("id=^{CREATED_ID}$");
        for (verb, options) in [
            ("start", &[][..]),
            ("stop", &[][..]),
            ("rm", &["--force"][..]),
        ] {
            let mut expected = v(&["podman", verb]);
            expected.extend(v(options));
            expected.extend(v(&["--filter", &filter]));
            assert_eq!(h.find(&["podman", verb]), expected);
        }
    }

    #[test]
    fn stable_id_operations_refuse_ambiguous_positional_references() {
        let h = Harness::new(&[], |args| Output {
            stdout: if args[1] == "ps" { CREATED_ID } else { "" }.into(),
            ..Output::default()
        });
        for error in [
            h.backend.rename(CREATED_ID, "backup").unwrap_err(),
            h.backend.label(CREATED_ID, LABEL_MANAGED).unwrap_err(),
            h.backend.root_shell(CREATED_ID, "true").unwrap_err(),
            h.backend.remove(CREATED_ID).unwrap_err(),
        ] {
            assert!(error.to_string().contains("ambiguous"), "{error:#}");
        }
        assert!(h.log.borrow().iter().all(|args| args[1] == "ps"));
        let selector = format!("name=^{CREATED_ID}$");
        assert_eq!(after(&h.find(&["podman", "ps"]), "--filter"), selector);
    }

    #[test]
    fn create_uses_private_cidfile_instead_of_stdout() {
        let h = Harness::new(&[], |args| {
            if let Some(i) = args.iter().position(|arg| arg == "--cidfile") {
                let cidfile = Path::new(&args[i + 1]);
                assert!(!cidfile.exists());
                assert_eq!(
                    cidfile
                        .parent()
                        .unwrap()
                        .metadata()
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
                std::fs::write(cidfile, CREATED_ID).unwrap();
            }
            Output {
                stdout: "unrelated create output".into(),
                truncated: true,
                ..Output::default()
            }
        });
        let home = h.path("home");
        let request = CreateRequest {
            name: "box",
            image: "img",
            home_dir: home.to_str().unwrap(),
            home_mount: false,
            policy: &CreatePolicy::default(),
        };
        assert_eq!(h.backend.create(&request).unwrap(), CREATED_ID);
        let cidfile = after(&h.find(&["podman", "create"]), "--cidfile");
        assert!(!Path::new(&cidfile).parent().unwrap().exists());
    }

    #[test]
    fn create_rejects_flags_that_bypass_runtime_name_ownership() {
        for flags in [
            v(&["--replace"]),
            v(&["--replace=true"]),
            v(&["--name", "other"]),
            v(&["--name=other"]),
            v(&["--cidfile", "other"]),
            v(&["--cidfile=other"]),
        ] {
            let policy = CreatePolicy {
                extra_flags: flags,
                ..CreatePolicy::default()
            };
            assert!(policy.validate().is_err(), "{:?}", policy.extra_flags);
        }
    }

    #[test]
    fn desktop_create_mounts_home_and_x11() {
        let h = Harness::new(
            &[("DISPLAY", ":0"), ("XAUTHORITY", "{root}/cookie")],
            create_response,
        );
        std::fs::write(h.path("cookie"), "cookie").unwrap();
        std::fs::create_dir_all(h.path("x11")).unwrap();
        let home = h.path("box-home").display().to_string();
        let request = CreateRequest {
            name: "box",
            image: "archlinux",
            home_dir: &home,
            home_mount: true,
            policy: &CreatePolicy {
                extra_flags: v(&["--device", "/dev/fuse"]),
                ..CreatePolicy::default()
            },
        };
        let id = h.backend.create(&request).unwrap();
        assert_eq!(id, CREATED_ID);
        h.backend.initialize(&id, &request).unwrap();
        assert_eq!(
            after(&h.find(&["podman", "start"]), "--filter"),
            format!("id=^{CREATED_ID}$")
        );
        let create = h.find(&["podman", "create"]);
        let mounts = volumes(&create);
        let host_home = h.path("host-home").display().to_string();
        let x11 = h.path("x11").display().to_string();
        let xauth = h.path("config/zaribox/box/xauth");
        assert!(mounts.contains(&format!("{host_home}:{host_home}:rw")));
        assert!(mounts.contains(&format!("{home}:{home}:rslave")));
        assert!(mounts.contains(&format!("{x11}:{x11}:ro,rslave")));
        assert!(mounts.contains(&format!("{}:{CONTAINER_XAUTHORITY}:ro", xauth.display())));
        assert_eq!(std::fs::read_to_string(xauth).unwrap(), "cookie");
        assert_eq!(after(&create, "--network"), "host");
        assert_eq!(
            &create[create.len() - 5..],
            &v(&["--device", "/dev/fuse", "archlinux", "sleep", "infinity"])[..]
        );
        let setup = h
            .log
            .borrow()
            .iter()
            .find(|c| c.last().unwrap().contains("getent passwd"))
            .cloned()
            .unwrap();
        assert!(setup.last().unwrap().contains("NOPASSWD"));
    }

    #[test]
    fn agent_create_rejects_root_before_creating_home_or_calling_podman() {
        let mut h = Harness::new(&[], create_response);
        h.backend.user_override.as_mut().unwrap().uid = 0;
        let home = h.path("home");
        let request = CreateRequest {
            name: "agent",
            image: "img",
            home_dir: home.to_str().unwrap(),
            home_mount: false,
            policy: &CreatePolicy {
                profile: Profile::Agent,
                network: Network::None,
                ..CreatePolicy::default()
            },
        };
        let error = h.backend.create(&request).unwrap_err();
        assert!(error.error.to_string().contains("non-root host user"));
        assert!(!home.exists());
        assert!(h.log.borrow().is_empty());
    }

    #[test]
    fn agent_start_rejects_root_before_calling_podman_start() {
        let mut h = Harness::new(&[], |_| Output {
            stdout: Profile::Agent.as_str().into(),
            ..Output::default()
        });
        h.backend.user_override.as_mut().unwrap().uid = 0;
        let error = h.backend.start("agent").unwrap_err();
        assert!(error.to_string().contains("non-root host user"));
        assert!(h.log.borrow().iter().all(|args| args[1] == "inspect"));
    }

    #[test]
    fn agent_create_is_isolated() {
        let h = Harness::new(&[("DISPLAY", ":0")], create_response);
        let policy = CreatePolicy {
            profile: Profile::Agent,
            network: Network::None,
            mounts: vec![MountSpec {
                source: PathBuf::from("/src"),
                target: s("/workspace"),
                options: s("ro"),
            }],
            workdir: Some(s("/workspace")),
            resources: Resources {
                cpus: Some(1.5),
                memory: Some(s("512m")),
                pids_limit: Some(128),
            },
            read_only_root: true,
            writable_tmpfs: v(&["/tmp:rw,size=64m"]),
            ..CreatePolicy::default()
        };
        let home = h.path("home").display().to_string();
        let request = CreateRequest {
            name: "agent",
            image: "img",
            home_dir: &home,
            home_mount: false,
            policy: &policy,
        };
        let id = h.backend.create(&request).unwrap();
        h.backend.initialize(&id, &request).unwrap();
        let create = h.find(&["podman", "create"]);
        assert_eq!(after(&create, "--network"), "none");
        assert_eq!(after(&create, "--userns"), "keep-id");
        assert_eq!(after(&create, "--user"), "1000:1000");
        assert!(create.contains(&format!("{LABEL_AGENT_START_POLICY}={AGENT_START_POLICY}")));
        assert_eq!(after(&create, "--ipc"), "private");
        assert_eq!(after(&create, "--cap-drop"), "all");
        assert_eq!(after(&create, "--cpus"), "1.5");
        assert_eq!(after(&create, "--pids-limit"), "128");
        assert_eq!(after(&create, "--workdir"), "/workspace");
        for expected in ["no-new-privileges", "--read-only", "/src:/workspace:ro"] {
            assert!(create.contains(&s(expected)), "{expected}");
        }
        assert!(
            !create
                .iter()
                .any(|a| a.contains("xauth") || a.starts_with("DISPLAY"))
        );
        assert!(
            !h.log
                .borrow()
                .iter()
                .any(|c| c.last().unwrap().contains("getent passwd"))
        );
    }

    #[test]
    fn agent_policy_rejects_escape_hatches() {
        let agent = CreatePolicy {
            profile: Profile::Agent,
            network: Network::None,
            ..CreatePolicy::default()
        };
        let flags = CreatePolicy {
            extra_flags: v(&["--privileged"]),
            ..agent.clone()
        };
        assert!(flags.validate().is_err());
        let host = CreatePolicy {
            network: Network::Host,
            ..agent
        };
        assert!(host.validate().is_err());
        let labels = CreatePolicy {
            labels: StringMap::from([(s(LABEL_MANAGED), s("x"))]),
            ..CreatePolicy::default()
        };
        assert!(labels.validate().is_err());
    }

    #[test]
    fn start_refreshes_xauthority_and_reports_failures() {
        let h = Harness::new(&[("XAUTHORITY", "{root}/cookie")], |args| {
            if args.starts_with(&v(&["podman", "start"])) {
                Output {
                    exit_code: 125,
                    stderr: s("crun: boom\n"),
                    ..Output::default()
                }
            } else {
                Output::default()
            }
        });
        let persisted = h.path("config/zaribox/box/xauth");
        std::fs::create_dir_all(persisted.parent().unwrap()).unwrap();
        std::fs::write(&persisted, "old").unwrap();
        std::fs::write(h.path("cookie"), "new").unwrap();
        let error = h.backend.start_with("box", None).unwrap_err();
        assert_eq!(error.to_string(), "podman start failed: crun: boom");
        assert_eq!(std::fs::read_to_string(persisted).unwrap(), "new");
    }

    #[test]
    fn exec_forwards_display_sockets() {
        let h = Harness::new(&[("XDG_RUNTIME_DIR", "{root}/runtime")], |args| Output {
            stdout: start_policy_response(args).unwrap_or_default().into(),
            ..Output::default()
        });
        std::fs::create_dir_all(h.path("runtime")).unwrap();
        std::fs::create_dir_all(h.path("x11")).unwrap();
        let _wayland = UnixListener::bind(h.path("runtime/wayland-1")).unwrap();
        let _x11 = UnixListener::bind(h.path("x11/X0")).unwrap();
        h.backend
            .exec("box", &v(&["true"]), &ExecOptions::default())
            .unwrap();
        let exec = h
            .log
            .borrow()
            .iter()
            .find(|c| c.starts_with(&v(&["podman", "exec"])) && c.last().unwrap() == "true")
            .cloned()
            .unwrap();
        for expected in [
            s("DISPLAY=:0"),
            s("WAYLAND_DISPLAY=wayland-1"),
            s("XDG_SESSION_TYPE=wayland"),
            format!("XDG_RUNTIME_DIR={}", h.path("runtime").display()),
        ] {
            assert!(exec.contains(&expected), "{expected} missing from {exec:?}");
        }

        let agent = ExecOptions {
            agent: Some(true),
            ..ExecOptions::default()
        };
        h.backend.exec("agent", &v(&["id"]), &agent).unwrap();
        let exec = h.find(&["podman", "exec", "--user", "0", "agent", "id"]);
        assert_eq!(exec.len(), 6);
    }

    #[test]
    fn agent_start_refuses_legacy_container_before_running_it() {
        let h = Harness::new(&[], |_| Output::default());
        let error = h.backend.start_with("agent", Some(true)).unwrap_err();
        assert!(error.to_string().contains("--recreate"));
        assert!(h.log.borrow().iter().all(|args| args[1] == "inspect"));
    }

    #[test]
    fn agent_start_does_not_run_privileged_commands() {
        let h = Harness::new(&[], |args| Output {
            stdout: start_policy_response(args).unwrap_or_default().into(),
            ..Output::default()
        });
        h.backend.start_with("agent", Some(true)).unwrap();
        let calls = h.log.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0][1], "inspect");
        assert_eq!(calls[1], v(&["podman", "start", "--", "agent"]));
    }

    #[test]
    fn enter_translates_the_working_directory() {
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let parent = cwd.parent().unwrap().display().to_string();
        let h = Harness::new(&[], move |args| {
            let stdout = if args[1] == "inspect" && args[3].contains(".Mounts") {
                format!("{parent}\t/run/host/p\n")
            } else if args[1] == "inspect" {
                s("/home/box")
            } else {
                String::new()
            };
            Output {
                stdout,
                ..Output::default()
            }
        });
        assert_eq!(h.backend.enter("box", &StringMap::new()).unwrap(), 0);
        let args = h.interactive.borrow()[0].clone();
        assert_eq!(&args[..3], &v(&["podman", "exec", "-it"])[..]);
        assert_eq!(
            after(&args, "--workdir"),
            format!("/run/host/p/{}", cwd.file_name().unwrap().to_string_lossy())
        );
        assert!(args.contains(&s("HOME=/home/box")));
    }

    #[test]
    fn mounted_workdir_prefers_deepest_mount() {
        let mounts = vec![
            (PathBuf::from("/"), PathBuf::from("/host")),
            (PathBuf::from("/usr"), PathBuf::from("/u")),
        ];
        assert_eq!(
            mounted_workdir(Path::new("/usr/lib"), &mounts).as_deref(),
            Some("/u/lib")
        );
        assert_eq!(
            mounted_workdir(Path::new("/usr"), &mounts).as_deref(),
            Some("/u")
        );
        assert_eq!(
            mounted_workdir(Path::new("/etc"), &mounts).as_deref(),
            Some("/host/etc")
        );
    }
}
