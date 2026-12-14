//! Build Podman command lines and provisioning scripts without running them.

use super::*;
use crate::paths;
use std::fmt::Display;
use std::path::Path;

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

    pub(super) fn check_agent_identity(&self) -> Result<()> {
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

pub(super) fn quote(text: &str) -> String {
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

/// Assemble the full `podman create` command line.
pub fn build_create_command(
    request: &CreateRequest<'_>,
    host: &CreateHost<'_>,
    cidfile: &str,
    session_args: impl FnOnce() -> Result<Vec<String>>,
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
        args.extend([
            s("--label"),
            format!(
                "{LABEL_DESKTOP_SESSION}={}",
                policy.desktop_session.runtime_label()
            ),
        ]);
        args.extend(session_args()?);
        if Path::new("/etc/localtime").exists() {
            args.extend(volume_args("/etc/localtime", "/etc/localtime", "ro"));
        }
    }
    args.extend(policy.extra_flags.iter().cloned());
    args.extend([s(image), s("sleep"), s("infinity")]);
    Ok(args)
}
