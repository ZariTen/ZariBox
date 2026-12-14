//! Manifest schema and validation.
//!
//! Two manifest flavours share one file format:
//!
//! * desktop boxes use flat top-level fields (`Name`, `Image`, `Packages`, ...),
//!   optionally combined with the structured sections;
//! * versioned AgentBoxes (`ApiVersion: zaribox.dev/v1`, `Kind: AgentBox`) must
//!   use the structured sections only.
//!
//! The YAML is deserialised with serde into `RawManifest`, then validated and
//! flattened into [`Manifest`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::paths;

pub type StringMap = BTreeMap<String, String>;

pub const API_VERSION: &str = "zaribox.dev/v1";

// ---------------------------------------------------------------------------
// Public model

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Kind {
    AgentBox,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    None,
    Private,
    Slirp4netns,
    Pasta,
    Host,
}

impl Network {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Private => "private",
            Self::Slirp4netns => "slirp4netns",
            Self::Pasta => "pasta",
            Self::Host => "host",
        }
    }
}

/// Profile names accepted in `Security.Profile`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProfileName {
    Agent,
    Restricted,
    Desktop,
    Default,
}

/// Effective security profile.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Desktop profile: host network/IPC by default, sudo, optional display/audio.
    #[default]
    Default,
    /// Hardened, isolated AgentBox.
    Agent,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Agent => "agent",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
pub struct Mount {
    #[serde(alias = "HostPath")]
    pub source: String,
    #[serde(alias = "ContainerPath")]
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
pub struct Resources {
    #[serde(rename = "CPUs")]
    pub cpus: Option<f64>,
    pub memory: Option<String>,
    pub pids_limit: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
pub struct Security {
    pub network: Option<Network>,
    pub profile: Option<ProfileName>,
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub read_only_root_filesystem: bool,
}

/// Opt-in host desktop session access (not supported by the agent profile).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopSession {
    pub graphics: bool,
    pub audio: bool,
}

/// A validated manifest.
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    /// Manifest location as it was found (not canonicalised).
    pub path: PathBuf,
    pub kind: Option<Kind>,
    pub name: String,
    /// Fully qualified image reference.
    pub image: String,
    pub home_dir: Option<PathBuf>,
    pub home_mount: bool,
    pub desktop_session: DesktopSession,
    pub extra_flags: Vec<String>,
    pub packages: Vec<String>,
    pub run: Vec<String>,
    pub env: StringMap,
    pub workdir: Option<String>,
    pub mounts: Vec<Mount>,
    pub ttl: Option<Duration>,
    pub labels: StringMap,
    /// Free-form metadata; not interpreted by ZariBox.
    pub annotations: StringMap,
    pub resources: Resources,
    pub security: Security,
}

impl Manifest {
    pub fn is_agent_box(&self) -> bool {
        self.kind == Some(Kind::AgentBox)
    }

    pub fn profile(&self) -> Profile {
        effective_profile(self.kind, self.security.profile)
    }

    /// Requested network, defaulting by profile.
    pub fn network(&self) -> Network {
        self.security.network.unwrap_or(match self.profile() {
            Profile::Agent => Network::None,
            Profile::Default => Network::Host,
        })
    }
}

/// AgentBoxes and the `agent`/`restricted` profile names select the hardened profile.
fn effective_profile(kind: Option<Kind>, name: Option<ProfileName>) -> Profile {
    match (kind, name) {
        (Some(Kind::AgentBox), _) | (_, Some(ProfileName::Agent | ProfileName::Restricted)) => {
            Profile::Agent
        }
        _ => Profile::Default,
    }
}

// ---------------------------------------------------------------------------
// Raw YAML schema

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct RawManifest {
    api_version: Option<String>,
    kind: Option<Kind>,
    #[serde(default)]
    metadata: RawMetadata,
    #[serde(default)]
    workspace: RawWorkspace,
    #[serde(default)]
    runtime: RawRuntime,
    #[serde(default)]
    resources: Resources,
    #[serde(default)]
    security: Security,
    // Flat desktop-box fields.
    name: Option<String>,
    image: Option<String>,
    home_dir: Option<String>,
    home_mount: Option<bool>,
    extra_flags: Option<String>,
    graphics: Option<bool>,
    audio: Option<bool>,
    packages: Option<Vec<String>>,
    run: Option<Vec<String>>,
}

impl RawManifest {
    fn flat_fields(&self) -> Vec<&'static str> {
        [
            ("Audio", self.audio.is_some()),
            ("ExtraFlags", self.extra_flags.is_some()),
            ("Graphics", self.graphics.is_some()),
            ("HomeDir", self.home_dir.is_some()),
            ("HomeMount", self.home_mount.is_some()),
            ("Image", self.image.is_some()),
            ("Name", self.name.is_some()),
            ("Packages", self.packages.is_some()),
            ("Run", self.run.is_some()),
        ]
        .into_iter()
        .filter_map(|(field, present)| present.then_some(field))
        .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct RawMetadata {
    name: Option<String>,
    #[serde(rename = "TTL")]
    ttl: Option<RawTtl>,
    #[serde(default)]
    labels: StringMap,
    #[serde(default)]
    annotations: StringMap,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTtl {
    Seconds(u64),
    Human(String),
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct RawWorkspace {
    home_dir: Option<String>,
    home_mount: Option<bool>,
    #[serde(default)]
    mounts: Vec<Mount>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct RawRuntime {
    image: Option<String>,
    packages: Option<Vec<String>>,
    run: Option<Vec<String>>,
    #[serde(default)]
    env: StringMap,
    workdir: Option<String>,
}

// ---------------------------------------------------------------------------
// Validators

/// Container names: 1-128 characters, alphanumeric first, then `[A-Za-z0-9_.-]`.
pub fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    text.len() <= 128
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// Package entries are passed to a root-run package manager: restrict them to
/// package/version syntax so a manifest cannot smuggle options.
fn is_safe_package(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "+._:@/~=-".contains(c))
}

fn is_env_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn trimmed_list(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Expand short image names to a fully qualified reference.
pub fn resolve_image(image: &str) -> String {
    let (reference, digest) = match image.split_once('@') {
        Some((reference, digest)) => (reference, Some(digest)),
        None => (image, None),
    };
    let first = reference.split('/').next().unwrap_or_default();
    let mut qualified = if !reference.contains('/') {
        format!("docker.io/library/{reference}")
    } else if !first.contains(['.', ':']) && first != "localhost" {
        format!("docker.io/{reference}")
    } else {
        reference.to_string()
    };
    match digest {
        Some(digest) => {
            qualified.push('@');
            qualified.push_str(digest);
        }
        None if !qualified
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .contains(':') =>
        {
            qualified.push_str(":latest");
        }
        None => {}
    }
    qualified
}

// ---------------------------------------------------------------------------
// Loading

/// Locate a manifest from an explicit argument or the current directory.
pub fn find_manifest(arg: Option<&str>) -> Result<PathBuf> {
    if let Some(arg) = arg.filter(|a| !a.is_empty()) {
        return [arg.to_string(), format!("{arg}.yaml"), format!("{arg}.yml")]
            .into_iter()
            .map(|candidate| paths::expand(&candidate))
            .find(|candidate| candidate.is_file())
            .with_context(|| format!("manifest not found: {arg}"));
    }
    let cwd = std::env::current_dir().context("cannot determine the current directory")?;
    let candidates = paths::list_dir(&cwd, |name| {
        name.ends_with(".yaml") || name.ends_with(".yml")
    });
    match candidates.as_slice() {
        [] => bail!(
            "No .yaml file found. Pass one explicitly or run from a directory containing one."
        ),
        [only] => Ok(only.clone()),
        many => {
            let names: Vec<String> = many
                .iter()
                .map(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            bail!(
                "Multiple YAML files found; pass one explicitly. Found: {}",
                names.join(", ")
            )
        }
    }
}

/// Read, parse and validate a manifest.
pub fn load(path: &Path) -> Result<Manifest> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&text, path)
}

/// Parse and validate manifest `text` as if it had been read from `path`.
pub fn parse(text: &str, path: &Path) -> Result<Manifest> {
    let raw: RawManifest = if text.trim().is_empty() {
        RawManifest::default()
    } else {
        serde_yaml::from_str(text)
            .with_context(|| format!("invalid manifest {}", path.display()))?
    };
    validate(raw, path).with_context(|| format!("invalid manifest {}", path.display()))
}

fn validate(raw: RawManifest, path: &Path) -> Result<Manifest> {
    ensure!(
        raw.api_version.is_some() == raw.kind.is_some(),
        "ApiVersion and Kind must be specified together"
    );
    if let Some(version) = &raw.api_version {
        ensure!(
            version == API_VERSION,
            "unsupported ApiVersion {version:?} (supported: {API_VERSION})"
        );
        let flat = raw.flat_fields();
        ensure!(
            flat.is_empty(),
            "versioned AgentBox manifests must use structured sections; found flat field(s): {}",
            flat.join(", ")
        );
    }

    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
    let name = trimmed(raw.metadata.name.or(raw.name))
        .or(stem)
        .unwrap_or_default();
    ensure!(
        is_name(&name),
        "container name {name:?} must be 1-128 characters, start with an alphanumeric \
         character, and contain only letters, digits, '.', '_' or '-'"
    );

    let Some(image) = trimmed(raw.runtime.image.or(raw.image)) else {
        bail!("an image is required (Image or Runtime.Image)");
    };

    let home_dir = trimmed(raw.workspace.home_dir.or(raw.home_dir)).map(|dir| paths::expand(&dir));
    let home_mount = raw.workspace.home_mount.or(raw.home_mount).unwrap_or(false);
    let desktop_session = DesktopSession {
        graphics: raw.graphics.unwrap_or(false),
        audio: raw.audio.unwrap_or(false),
    };

    let extra_flags = match trimmed(raw.extra_flags) {
        Some(flags) => shlex::split(&flags).context("ExtraFlags contains unbalanced quotes")?,
        None => Vec::new(),
    };

    let packages = trimmed_list(raw.runtime.packages.or(raw.packages).unwrap_or_default());
    if let Some(bad) = packages.iter().find(|p| !is_safe_package(p)) {
        bail!("{bad:?} is not a safe package specification");
    }
    let run = trimmed_list(raw.runtime.run.or(raw.run).unwrap_or_default());

    if let Some(key) = raw.runtime.env.keys().find(|k| !is_env_name(k)) {
        bail!("invalid environment variable name {key:?}");
    }
    let workdir = trimmed(raw.runtime.workdir);
    if workdir.as_deref().is_some_and(|w| !w.starts_with('/')) {
        bail!("Runtime.Workdir must be an absolute container path");
    }

    let agent = effective_profile(raw.kind, raw.security.profile) == Profile::Agent;
    for (index, mount) in raw.workspace.mounts.iter().enumerate() {
        ensure!(
            !mount.source.trim().is_empty(),
            "Workspace.Mounts[{index}].Source must not be empty"
        );
        ensure!(
            mount.target.starts_with('/'),
            "Workspace.Mounts[{index}].Target must be an absolute container path"
        );
        if agent {
            let unsafe_options: Vec<&str> = mount
                .options
                .iter()
                .map(String::as_str)
                .filter(|o| !["nodev", "nosuid", "noexec"].contains(o))
                .collect();
            ensure!(
                unsafe_options.is_empty(),
                "unsafe AgentBox mount option(s): {}",
                unsafe_options.join(", ")
            );
        }
    }

    let ttl = match raw.metadata.ttl {
        None => None,
        Some(RawTtl::Seconds(seconds)) => Some(Duration::from_secs(seconds)),
        Some(RawTtl::Human(text)) => {
            Some(humantime::parse_duration(text.trim()).with_context(|| {
                format!("Metadata.TTL {text:?} is not a duration such as '30m'")
            })?)
        }
    };

    let resources = raw.resources;
    if let Some(cpus) = resources.cpus {
        ensure!(
            cpus.is_finite() && cpus > 0.0,
            "Resources.CPUs must be a positive number"
        );
    }
    ensure!(
        resources.pids_limit != Some(0),
        "Resources.PidsLimit must be a positive integer"
    );
    ensure!(
        resources
            .memory
            .as_deref()
            .is_none_or(|m| !m.trim().is_empty()),
        "Resources.Memory must not be empty"
    );
    ensure!(
        raw.metadata.labels.keys().all(|k| !k.is_empty()),
        "Metadata.Labels keys must not be empty"
    );

    let security = raw.security;
    if raw.kind == Some(Kind::AgentBox) {
        ensure!(
            !matches!(
                security.profile,
                Some(ProfileName::Desktop | ProfileName::Default)
            ),
            "AgentBox manifests cannot select a desktop/default profile"
        );
    }
    if agent {
        ensure!(
            security.network != Some(Network::Host),
            "host networking is not allowed with the agent security profile"
        );
        ensure!(
            !home_mount,
            "HomeMount is not allowed with the agent security profile"
        );
        ensure!(
            !desktop_session.graphics && !desktop_session.audio,
            "Graphics and Audio are not allowed with the agent security profile"
        );
        ensure!(
            extra_flags.is_empty(),
            "ExtraFlags are not allowed with the agent security profile"
        );
        ensure!(
            !security.privileged,
            "privileged containers are not allowed with the agent security profile"
        );
        ensure!(
            !security.read_only_root_filesystem || (packages.is_empty() && run.is_empty()),
            "ReadOnlyRootFilesystem cannot be combined with Packages or Run; use a prebuilt image"
        );
    } else {
        ensure!(
            !security.privileged,
            "Security.Privileged is not supported; use an explicit trusted Podman workflow"
        );
    }

    Ok(Manifest {
        path: path.to_path_buf(),
        kind: raw.kind,
        name,
        image: resolve_image(&image),
        home_dir,
        home_mount,
        desktop_session,
        extra_flags,
        packages,
        run,
        env: raw.runtime.env,
        workdir,
        mounts: raw.workspace.mounts,
        ttl,
        labels: raw.metadata.labels,
        annotations: raw.metadata.annotations,
        resources,
        security,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_str(file: &str, body: &str) -> Result<Manifest> {
        parse(body, &Path::new("/tmp").join(file))
    }

    fn error(body: &str) -> String {
        format!("{:#}", load_str("box.yaml", body).unwrap_err())
    }

    #[test]
    fn desktop_session_options_are_independent_and_agent_manifests_reject_them() {
        for option in ["Graphics", "Audio"] {
            let body = format!("Image: alpine\n{option}: true\n");
            assert!(load_str("box.yaml", &body).is_ok(), "{body}");
            let body = format!("{body}Security: {{Profile: restricted}}\n");
            assert!(error(&body).contains("not allowed with the agent security profile"));
            let body = format!(
                "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime: {{Image: alpine}}\n{option}: true\n"
            );
            assert!(error(&body).contains("must use structured sections"));
        }
    }

    #[test]
    fn resolve_image_variants() {
        for (input, expected) in [
            ("archlinux", "docker.io/library/archlinux:latest"),
            ("archlinux:rolling", "docker.io/library/archlinux:rolling"),
            ("ghcr.io/user/repo:v1", "ghcr.io/user/repo:v1"),
            ("ghcr.io/user/repo", "ghcr.io/user/repo:latest"),
            ("user/repo", "docker.io/user/repo:latest"),
            ("localhost/img", "localhost/img:latest"),
            ("localhost:5000/img", "localhost:5000/img:latest"),
            ("alpine@sha256:abc", "docker.io/library/alpine@sha256:abc"),
        ] {
            assert_eq!(resolve_image(input), expected, "{input}");
        }
    }

    #[test]
    fn desktop_manifest() {
        let manifest = load_str(
            "devbox.yaml",
            "Image: archlinux\nHomeMount: true\nPackages: [git, ' neovim ', '']\n\
             ExtraFlags: --device '/dev/fuse' --cap-add SYS_ADMIN\n",
        )
        .unwrap();
        assert_eq!(manifest.name, "devbox");
        assert_eq!(manifest.image, "docker.io/library/archlinux:latest");
        assert_eq!(manifest.packages, ["git", "neovim"]);
        assert_eq!(
            manifest.extra_flags,
            ["--device", "/dev/fuse", "--cap-add", "SYS_ADMIN"]
        );
        assert_eq!(manifest.profile(), Profile::Default);
        assert_eq!(manifest.network(), Network::Host);
    }

    #[test]
    fn agent_manifest() {
        let manifest = load_str(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  Name: coding-agent\n  TTL: 2h 30m\n\
             Workspace:\n  Mounts:\n    - Source: ./src\n      Target: /workspace\n      ReadOnly: true\n      Options: [nodev]\n\
             Runtime:\n  Image: python:3.12\n  Env:\n    MODE: test\n  Workdir: /workspace\n\
             Resources:\n  CPUs: 1.5\n  PidsLimit: 256\nSecurity:\n  Profile: restricted\n",
        )
        .unwrap();
        assert!(manifest.is_agent_box());
        assert_eq!(manifest.profile(), Profile::Agent);
        assert_eq!(manifest.network(), Network::None);
        assert_eq!(manifest.ttl, Some(Duration::from_secs(9000)));
        assert_eq!(manifest.mounts[0].target, "/workspace");
        assert_eq!(manifest.resources.cpus, Some(1.5));
    }

    #[test]
    fn rejects_invalid_manifests() {
        let agent = "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: alpine\n";
        for (body, needle) in [
            (
                "Image: alpine\nBackend: podman\n",
                "unknown field `Backend`",
            ),
            ("Image: alpine\nPackages: git\n", "Packages"),
            ("Image: alpine\nHomeMount: 1\n", "HomeMount"),
            ("Name: ../bad\nImage: alpine\n", "container name"),
            ("Name: devbox\n", "an image is required"),
            (
                "Image: alpine\nResources:\n  GPU: 1\n",
                "unknown field `GPU`",
            ),
            (
                "Image: alpine\nResources:\n  CPUs: 0\n",
                "CPUs must be a positive",
            ),
            ("Image: alpine\nResources:\n  PidsLimit: 1.5\n", "PidsLimit"),
            (
                "Image: alpine\nMetadata:\n  TTL: tomorrow\n",
                "Metadata.TTL",
            ),
            (
                "Image: alpine\nSecurity:\n  Network: bogus\n",
                "unknown variant `bogus`",
            ),
            (
                "Image: alpine\nExtraFlags: \"--x 'y\"\n",
                "unbalanced quotes",
            ),
            (
                "Image: alpine\nSecurity:\n  Privileged: true\n",
                "not supported",
            ),
            (
                "Image: alpine\nWorkspace:\n  Mounts:\n    - Source: .\n      Target: rel\n",
                "absolute container path",
            ),
            (
                "Image: alpine\nWorkspace:\n  Mounts:\n    - Source: .\n      HostPath: .\n      Target: /x\n",
                "duplicate field",
            ),
            ("- a\n", "invalid manifest"),
            ("ApiVersion: zaribox.dev/v1\nImage: alpine\n", "together"),
            (
                "ApiVersion: zaribox.dev/v2\nKind: AgentBox\n",
                "unsupported ApiVersion",
            ),
            (
                "ApiVersion: zaribox.dev/v1\nKind: Other\n",
                "unknown variant `Other`",
            ),
            (
                "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nImage: alpine\n",
                "flat field(s): Image",
            ),
        ] {
            let message = error(body);
            assert!(message.contains(needle), "{body:?}: {message}");
        }
        for (extra, needle) in [
            ("Security:\n  Network: host\n", "host networking"),
            ("Security:\n  Profile: desktop\n", "desktop/default"),
            (
                "Runtime:\n  Image: alpine\n  Packages: ['--force']\n",
                "safe package",
            ),
            (
                "Workspace:\n  Mounts:\n    - Source: .\n      Target: /w\n      Options: [suid]\n",
                "unsafe AgentBox mount option(s): suid",
            ),
        ] {
            let body = if extra.starts_with("Runtime") {
                format!("ApiVersion: zaribox.dev/v1\nKind: AgentBox\n{extra}")
            } else {
                format!("{agent}{extra}")
            };
            let message = error(&body);
            assert!(message.contains(needle), "{body:?}: {message}");
        }
    }

    #[test]
    fn ttl_formats() {
        for (ttl, secs) in [
            ("90s", 90),
            ("1h30m", 5400),
            ("2d", 172_800),
            ("1w", 604_800),
            ("3600", 3600),
        ] {
            let manifest = load_str(
                "box.yaml",
                &format!("Image: alpine\nMetadata:\n  TTL: {ttl}\n"),
            )
            .unwrap();
            assert_eq!(manifest.ttl, Some(Duration::from_secs(secs)), "{ttl}");
        }
    }

    #[test]
    fn bundled_examples_are_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let examples = paths::list_dir(&dir, |name| name.ends_with(".yaml"));
        assert!(!examples.is_empty());
        for example in examples {
            load(&example).unwrap_or_else(|e| panic!("{}: {e:#}", example.display()));
        }
    }

    #[test]
    fn package_specification_grammar() {
        assert!(is_safe_package("libfoo:amd64=1.2~rc1-1"));
        for bad in ["--option", "git curl", "$(id)", "/tmp/pkg"] {
            assert!(!is_safe_package(bad), "{bad}");
        }
    }
}
