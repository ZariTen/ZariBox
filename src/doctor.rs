//! One-shot host readiness checks (`zaribox doctor`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::unistd::Uid;
use serde::Serialize;

use crate::logging;
use crate::paths;
use crate::process::{self, RunOptions};
use crate::state;

/// Outcome of a single probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    Warn,
    Info,
}

impl Status {
    fn badge(self) -> (&'static str, &'static str) {
        match self {
            Self::Pass => ("[ok]", logging::GRN),
            Self::Fail => ("[fail]", logging::RED),
            Self::Warn => ("[warn]", logging::YLW),
            Self::Info => ("[info]", logging::BLU),
        }
    }
}

fn check_title(id: &str) -> &str {
    match id {
        "podman_path" => "Podman on PATH",
        "podman_info" => "Podman usable",
        "rootless" => "Rootless mode",
        "cgroup" => "Cgroup support",
        "state_dir" => "State directory",
        "mcp_root" => "MCP project root",
        other => other,
    }
}

/// One readiness check and optional remediation hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub status: Status,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Check {
    fn new(id: &'static str, status: Status, message: impl Into<String>) -> Self {
        Self {
            id,
            status,
            message: message.into(),
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Aggregate doctor report (JSON `data` payload).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    /// True when no check has [`Status::Fail`].
    pub ok: bool,
    pub checks: Vec<Check>,
}

impl Report {
    fn from_checks(checks: Vec<Check>) -> Self {
        let ok = checks.iter().all(|c| c.status != Status::Fail);
        Self { ok, checks }
    }
}

/// Hooks used by [`run`] so unit tests can avoid calling a real Podman.
pub struct Hooks {
    pub podman_on_path: Box<dyn Fn() -> bool>,
    pub podman_info: Box<dyn Fn() -> Result<PodmanInfo, String>>,
    pub uid: Box<dyn Fn() -> u32>,
    pub state_root: Box<dyn Fn() -> PathBuf>,
    pub mcp_root: Box<dyn Fn() -> Option<String>>,
    pub cgroup_fs_present: Box<dyn Fn() -> bool>,
}

/// Subset of `podman info` used by doctor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodmanInfo {
    pub rootless: Option<bool>,
    pub cgroup_manager: Option<String>,
    pub version: Option<String>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            podman_on_path: Box::new(|| process::command_exists("podman")),
            podman_info: Box::new(probe_podman_info),
            uid: Box::new(|| Uid::current().as_raw()),
            state_root: Box::new(state::state_root),
            mcp_root: Box::new(|| paths::env_nonempty("ZARIBOX_MCP_ROOT")),
            cgroup_fs_present: Box::new(|| Path::new("/sys/fs/cgroup").is_dir()),
        }
    }
}

/// Run every readiness probe.
pub fn run() -> Report {
    run_with(&Hooks::default())
}

/// Run probes with custom hooks (tests).
pub fn run_with(hooks: &Hooks) -> Report {
    let available = (hooks.podman_on_path)();
    let probe = available.then(&*hooks.podman_info);
    let info = probe.as_ref().and_then(|r| r.as_ref().ok());
    Report::from_checks(vec![
        check_podman_path(available),
        check_podman_usable(probe.as_ref()),
        check_rootless((hooks.uid)(), info),
        check_cgroup(&*hooks.cgroup_fs_present, info),
        check_state_dir(&(hooks.state_root)()),
        check_mcp_root((hooks.mcp_root)()),
    ])
}

fn check_podman_path(available: bool) -> Check {
    if available {
        Check::new("podman_path", Status::Pass, "podman is on PATH")
    } else {
        Check::new("podman_path", Status::Fail, "podman was not found on PATH")
            .with_hint("Install Podman and ensure `podman` is available in this shell's PATH")
    }
}

fn check_podman_usable(info: Option<&Result<PodmanInfo, String>>) -> Check {
    let id = "podman_info";
    match info {
        None => Check::new(id, Status::Fail, "skipped podman info because podman is missing")
            .with_hint("Install Podman, then re-run `zaribox doctor`"),
        Some(Ok(info)) => {
            let version = info.version.as_deref().unwrap_or("unknown");
            Check::new(id, Status::Pass, format!("podman info succeeded (version {version})"))
        }
        Some(Err(error)) => Check::new(id, Status::Fail, format!("podman info failed: {error}"))
            .with_hint(
                "Run `podman info` manually and fix any socket, permission, or service errors it reports",
            ),
    }
}

fn check_rootless(uid: u32, info: Option<&PodmanInfo>) -> Check {
    let podman_rootless = info.and_then(|i| i.rootless);
    if uid == 0 {
        return Check::new(
            "rootless",
            Status::Warn,
            "running as uid 0 (root); ZariBox prefers rootless Podman",
        )
        .with_hint("Run as a normal user so AgentBox keep-id / rootless defaults apply");
    }
    match podman_rootless {
        Some(true) => Check::new(
            "rootless",
            Status::Pass,
            format!("rootless Podman ready (uid {uid})"),
        ),
        Some(false) => Check::new(
            "rootless",
            Status::Warn,
            format!("Podman reports rootful mode while host uid is {uid}"),
        )
        .with_hint("Prefer a rootless Podman installation for AgentBox isolation"),
        None => Check::new(
            "rootless",
            Status::Pass,
            format!("host uid {uid} (rootless expected)"),
        ),
    }
}

fn check_cgroup(cgroup_fs: &dyn Fn() -> bool, info: Option<&PodmanInfo>) -> Check {
    if let Some(manager) = info.and_then(|i| i.cgroup_manager.as_deref()) {
        if manager.is_empty() || manager.eq_ignore_ascii_case("none") {
            return Check::new(
                "cgroup",
                Status::Warn,
                format!("Podman cgroup manager is {manager:?}"),
            )
            .with_hint(
                "Enable cgroup v2 (unified hierarchy) so resource limits apply inside boxes",
            );
        }
        return Check::new("cgroup", Status::Pass, format!("cgroup manager: {manager}"));
    }
    if cgroup_fs() {
        Check::new("cgroup", Status::Pass, "/sys/fs/cgroup is present")
    } else {
        Check::new(
            "cgroup",
            Status::Warn,
            "/sys/fs/cgroup is missing; resource limits may not apply",
        )
        .with_hint("Use a kernel/distro with cgroup v2 mounted at /sys/fs/cgroup")
    }
}

fn check_state_dir(root: &Path) -> Check {
    match ensure_writable_dir(root) {
        Ok(()) => Check::new(
            "state_dir",
            Status::Pass,
            format!("state directory is writable ({})", root.display()),
        ),
        Err(error) => Check::new(
            "state_dir",
            Status::Fail,
            format!(
                "state directory is not writable ({}): {error}",
                root.display()
            ),
        )
        .with_hint(
            "Fix permissions on the state path, or set ZARIBOX_STATE_HOME to a writable directory",
        ),
    }
}

fn check_mcp_root(raw: Option<String>) -> Check {
    let id = "mcp_root";
    let Some(value) = raw else {
        return Check::new(
            id,
            Status::Info,
            "ZARIBOX_MCP_ROOT is unset (ok for desktop CLI use; required for zaribox-mcp)",
        );
    };
    let path = paths::canonical(paths::expand(&value));
    let display = path.display();
    if path.is_dir() {
        Check::new(
            id,
            Status::Pass,
            format!("ZARIBOX_MCP_ROOT is a directory ({display})"),
        )
    } else if path.exists() {
        Check::new(
            id,
            Status::Fail,
            format!("ZARIBOX_MCP_ROOT exists but is not a directory ({display})"),
        )
        .with_hint("Point ZARIBOX_MCP_ROOT at the project directory you want zaribox-mcp to manage")
    } else {
        Check::new(
            id,
            Status::Fail,
            format!("ZARIBOX_MCP_ROOT does not exist ({display})"),
        )
        .with_hint("Create the project directory or export ZARIBOX_MCP_ROOT to an existing path")
    }
}

fn ensure_writable_dir(root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let probe = root.join(".zaribox-doctor-write-test");
    std::fs::write(&probe, b"ok").map_err(|e| e.to_string())?;
    std::fs::remove_file(&probe).map_err(|e| e.to_string())?;
    Ok(())
}

fn probe_podman_info() -> Result<PodmanInfo, String> {
    let output = process::run(
        &[
            "podman".into(),
            "info".into(),
            "--format".into(),
            "{{.Version.Version}}|{{.Host.Security.Rootless}}|{{.Host.CgroupManager}}".into(),
        ],
        RunOptions {
            capture: true,
            timeout: Some(Duration::from_secs(15)),
            max_output: Some(64 * 1024),
        },
    )
    .map_err(|e| format!("{e:#}"))?;
    if !output.success() {
        let detail = output.stderr.trim();
        if detail.is_empty() {
            return Err(format!("exit {}", output.exit_code));
        }
        return Err(detail.to_string());
    }
    let line = output.stdout.lines().next().unwrap_or("").trim();
    let mut parts = line.splitn(3, '|');
    let version = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let rootless = parts.next().and_then(|raw| match raw.trim() {
        "true" | "True" | "1" => Some(true),
        "false" | "False" | "0" => Some(false),
        _ => None,
    });
    let cgroup_manager = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(PodmanInfo {
        rootless,
        cgroup_manager,
        version: version.map(str::to_string),
    })
}

/// Human-readable multi-line summary (ANSI colors when stdout is a TTY).
pub fn render(report: &Report) -> String {
    let colorize = logging::stdout_color();
    let count = |status| report.checks.iter().filter(|c| c.status == status).count();
    let failed = count(Status::Fail);
    let warned = count(Status::Warn);
    let (color, summary) = if !report.ok {
        (
            logging::RED,
            format!("{failed} failed, {warned} warning(s)"),
        )
    } else if warned > 0 {
        (logging::YLW, format!("passed with {warned} warning(s)"))
    } else {
        (logging::GRN, "all checks passed".to_owned())
    };
    let headline = logging::paint(color, &format!("ZariBox doctor -- {summary}"), colorize);

    let title_width = report
        .checks
        .iter()
        .map(|c| check_title(c.id).chars().count())
        .max()
        .unwrap_or(0);

    let mut lines = Vec::with_capacity(report.checks.len() * 2 + 2);
    lines.push(headline);
    lines.push(String::new());
    for check in &report.checks {
        let (tag_plain, color) = check.status.badge();
        let tag = logging::paint(color, tag_plain, colorize);
        let title = check_title(check.id);
        let pad = " ".repeat(title_width.saturating_sub(title.chars().count()));
        // Keep the status column fixed-width on the plain tag so ANSI codes do not
        // disturb alignment.
        let tag_pad = " ".repeat(6usize.saturating_sub(tag_plain.chars().count()));
        lines.push(format!(
            "  {tag}{tag_pad}  {title}{pad}  {message}",
            message = check.message
        ));
        if let Some(hint) = &check.hint {
            lines.push(format!("          -> {hint}"));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks_ok(state: PathBuf) -> Hooks {
        Hooks {
            podman_on_path: Box::new(|| true),
            podman_info: Box::new(|| {
                Ok(PodmanInfo {
                    rootless: Some(true),
                    cgroup_manager: Some("systemd".into()),
                    version: Some("5.0.0".into()),
                })
            }),
            uid: Box::new(|| 1000),
            state_root: Box::new({
                let state = state.clone();
                move || state.clone()
            }),
            mcp_root: Box::new(|| None),
            cgroup_fs_present: Box::new(|| true),
        }
    }

    #[test]
    fn all_pass_when_environment_is_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let report = run_with(&hooks_ok(dir.path().join("state")));
        assert!(report.ok, "{report:?}");
        assert!(report.checks.iter().all(|c| c.status != Status::Fail));
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.id == "mcp_root" && c.status == Status::Info)
        );
        let text = render(&report);
        assert!(text.contains("all checks passed"), "{text}");
        assert!(text.contains("Podman on PATH"), "{text}");
        assert!(text.contains("[ok]"), "{text}");
    }

    #[test]
    fn failed_podman_info_uses_host_probes() {
        let dir = tempfile::tempdir().unwrap();
        let report = run_with(&Hooks {
            podman_info: Box::new(|| Err("unavailable".into())),
            cgroup_fs_present: Box::new(|| false),
            ..hooks_ok(dir.path().join("state"))
        });
        let status = |id| report.checks.iter().find(|c| c.id == id).unwrap().status;
        assert_eq!(status("podman_info"), Status::Fail);
        assert_eq!(status("rootless"), Status::Pass);
        assert_eq!(status("cgroup"), Status::Warn);
    }

    #[test]
    fn missing_podman_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let hooks = Hooks {
            podman_on_path: Box::new(|| false),
            podman_info: Box::new(|| unreachable!("podman info should be skipped")),
            uid: Box::new(|| 1000),
            state_root: Box::new(move || state.clone()),
            mcp_root: Box::new(|| None),
            cgroup_fs_present: Box::new(|| true),
        };
        let report = run_with(&hooks);
        assert!(!report.ok);
        let podman = report
            .checks
            .iter()
            .find(|c| c.id == "podman_path")
            .unwrap();
        assert_eq!(podman.status, Status::Fail);
        let info = report
            .checks
            .iter()
            .find(|c| c.id == "podman_info")
            .unwrap();
        assert_eq!(info.status, Status::Fail);
    }

    #[test]
    fn mcp_root_and_state_dir_probes() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let project_ok = project.clone();
        let hooks = Hooks {
            podman_on_path: Box::new(|| true),
            podman_info: Box::new(|| Ok(PodmanInfo::default())),
            uid: Box::new(|| 1000),
            state_root: Box::new({
                let state = state.clone();
                move || state.clone()
            }),
            mcp_root: Box::new(move || Some(project_ok.to_string_lossy().into_owned())),
            cgroup_fs_present: Box::new(|| true),
        };
        let report = run_with(&hooks);
        assert!(report.ok, "{report:?}");
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.id == "mcp_root" && c.status == Status::Pass)
        );

        let missing = dir.path().join("missing-mcp");
        let hooks = Hooks {
            podman_on_path: Box::new(|| true),
            podman_info: Box::new(|| Ok(PodmanInfo::default())),
            uid: Box::new(|| 1000),
            state_root: Box::new(move || state.clone()),
            mcp_root: Box::new(move || Some(missing.to_string_lossy().into_owned())),
            cgroup_fs_present: Box::new(|| true),
        };
        let report = run_with(&hooks);
        assert!(!report.ok);
        let mcp = report.checks.iter().find(|c| c.id == "mcp_root").unwrap();
        assert_eq!(mcp.status, Status::Fail);
    }

    #[test]
    fn root_uid_warns() {
        let dir = tempfile::tempdir().unwrap();
        let mut hooks = hooks_ok(dir.path().join("state"));
        hooks.uid = Box::new(|| 0);
        let report = run_with(&hooks);
        assert!(report.ok);
        let rootless = report.checks.iter().find(|c| c.id == "rootless").unwrap();
        assert_eq!(rootless.status, Status::Warn);
    }

    #[test]
    fn human_render_is_scannable() {
        crate::logging::set_color_enabled(false);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let hooks = Hooks {
            podman_on_path: Box::new(|| false),
            podman_info: Box::new(|| unreachable!()),
            uid: Box::new(|| 1000),
            state_root: Box::new(move || state.clone()),
            mcp_root: Box::new(|| None),
            cgroup_fs_present: Box::new(|| true),
        };
        let text = render(&run_with(&hooks));
        assert!(text.contains("ZariBox doctor --"), "{text}");
        assert!(text.contains("[fail]"), "{text}");
        assert!(text.contains("Podman on PATH"), "{text}");
        assert!(text.contains("-> "), "{text}");
    }
}
