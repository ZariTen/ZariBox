//! Persistent project state: records, locks, operation sessions, and the
//! container identity digest.
//!
//! Layout under [`state_root`]:
//!
//! ```text
//! projects/<project-id>/state.json   ProjectRecord
//! locks/<project-id>.lock            advisory lock file
//! locks/<project-id>.identity-key    private local key (not in ProjectRecord)
//! sessions/<operation-id>.json       in-flight operation lease
//! ```
//! Mutators acquire the project lock first, then the runtime-name lock, and
//! hold both through rollback. Runtime locks are outside the configurable state
//! root so projects with different state directories share the same name lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{Manifest, Mount, Network, Profile, Resources, StringMap};
use crate::engine::MountSpec;
use crate::paths;

pub const SCHEMA_VERSION: u32 = 1;
const SESSION_LEASE: Duration = Duration::from_secs(3600);

// ---------------------------------------------------------------------------
// Utilities

pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Seconds since the Unix epoch.
pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// RFC 3339 UTC timestamp with second precision.
pub fn timestamp() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}

pub fn new_operation_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Atomically replace `path` with `contents` (temp file + rename). An existing
/// file keeps its permissions; new files are created `0600`.
pub fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    let mode = std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o600);
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("cannot create a temporary file in {}", parent.display()))?;
    file.write_all(contents.as_bytes())?;
    file.as_file().sync_all()?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.persist(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Identity digest and package drift

/// The original identity encoding. Keep it unchanged for older project records.
#[derive(Serialize)]
struct LegacyIdentity<'a> {
    name: &'a str,
    image: &'a str,
    home_dir: Option<&'a Path>,
    home_mount: bool,
    extra_flags: &'a [String],
    mounts: &'a [Mount],
    env: &'a StringMap,
    workdir: Option<&'a str>,
    run: &'a [String],
    network: Network,
    profile: Profile,
    resources: Resources,
    read_only_root: bool,
}

/// Resource limits actually applied: AgentBoxes get defaults for unset values.
pub fn effective_resources(manifest: &Manifest) -> Resources {
    let mut resources = manifest.resources.clone();
    if manifest.profile() == Profile::Agent {
        resources.cpus.get_or_insert(2.0);
        resources.memory.get_or_insert_with(|| "2g".into());
        resources.pids_limit.get_or_insert(256);
    }
    resources
}

fn legacy_identity(manifest: &Manifest) -> LegacyIdentity<'_> {
    LegacyIdentity {
        name: &manifest.name,
        image: &manifest.image,
        home_dir: manifest.home_dir.as_deref(),
        home_mount: manifest.home_mount,
        extra_flags: &manifest.extra_flags,
        mounts: &manifest.mounts,
        env: &manifest.env,
        workdir: manifest.workdir.as_deref(),
        run: &manifest.run,
        network: manifest.network(),
        profile: manifest.profile(),
        resources: effective_resources(manifest),
        read_only_root: manifest.security.read_only_root_filesystem,
    }
}

/// Original aggregate digest, also preserved in new records for downgrade compatibility.
pub fn identity_digest(manifest: &Manifest) -> String {
    sha256_hex(serde_json::to_vec(&legacy_identity(manifest)).expect("identity serialises"))
}

pub(crate) type IdentityKey = [u8; 32];

/// HMAC-SHA256 with a fixed 32-byte key (SHA-256's block size is 64 bytes).
fn hmac_sha256(key: &IdentityKey, data: &[&[u8]]) -> IdentityKey {
    let mut ipad = [0x36; 64];
    let mut opad = [0x5c; 64];
    for (i, byte) in key.iter().enumerate() {
        ipad[i] ^= byte;
        opad[i] ^= byte;
    }
    let mut inner = Sha256::new_with_prefix(ipad);
    for part in data {
        inner.update(part);
    }
    let mut outer = Sha256::new_with_prefix(opad);
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Stores keyed field fingerprints, not values. This is not a full OCI policy snapshot.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct IdentityFields(BTreeMap<String, String>);

impl IdentityFields {
    const KEY_CHECK: &str = "_key_check";

    pub(crate) fn new(
        manifest: &Manifest,
        home: &Path,
        mounts: &[MountSpec],
        key: &IdentityKey,
        runtime_id: &str,
    ) -> Self {
        use serde_json::{Value, json, to_value};

        let Value::Object(mut fields) =
            to_value(legacy_identity(manifest)).expect("identity serialises")
        else {
            unreachable!("identity is an object");
        };
        let home = home.to_string_lossy();
        // PodmanBackend uses the same home path for the default working directory.
        let home = home.trim_end_matches('/');
        fields.insert("home_dir".into(), json!(home));
        fields.insert(
            "mounts".into(),
            json!(
                mounts
                    .iter()
                    .map(|mount| (
                        mount.source.to_string_lossy(),
                        &mount.target,
                        &mount.options
                    ))
                    .collect::<Vec<_>>()
            ),
        );
        fields.insert(
            "workdir".into(),
            json!(manifest.workdir.as_deref().unwrap_or(home)),
        );
        fields.insert("labels".into(), json!(manifest.labels));
        if manifest.profile() == Profile::Default {
            fields.insert("audio".into(), json!(manifest.desktop_session.audio));
            fields.insert("graphics".into(), json!(manifest.desktop_session.graphics));
        }
        // A different runtime gets a distinct derived key even for identical manifests.
        let key = hmac_sha256(
            key,
            &[b"zaribox applied fields v1\0", runtime_id.as_bytes()],
        );
        fields.insert(Self::KEY_CHECK.into(), Value::Null);
        Self(
            fields
                .into_iter()
                .map(|(field, value)| {
                    let hash = hmac_sha256(
                        &key,
                        &[field.as_bytes(), b"\0", value.to_string().as_bytes()],
                    );
                    (field, hex(&hash))
                })
                .collect(),
        )
    }

    pub(crate) fn changed_since(&self, applied: &Self) -> Option<Vec<String>> {
        (self.0[Self::KEY_CHECK] == *applied.0.get(Self::KEY_CHECK)?).then(|| {
            self.0
                .iter()
                .filter(|(field, hash)| applied.0.get(*field) != Some(*hash))
                .map(|(field, _)| field.clone())
                .collect()
        })
    }
}

/// Packages to install and remove, each sorted and de-duplicated.
pub fn package_drift(desired: &[String], applied: &[String]) -> (Vec<String>, Vec<String>) {
    let desired: BTreeSet<_> = desired.iter().collect();
    let applied: BTreeSet<_> = applied.iter().collect();
    (
        desired.difference(&applied).copied().cloned().collect(),
        applied.difference(&desired).copied().cloned().collect(),
    )
}

// ---------------------------------------------------------------------------
// Project state

/// `$ZARIBOX_STATE_HOME`, else `$XDG_STATE_HOME/zaribox`, else
/// `~/.local/state/zaribox`.
pub fn state_root() -> PathBuf {
    if let Some(dir) = paths::env_nonempty("ZARIBOX_STATE_HOME") {
        return paths::expand(&dir);
    }
    paths::env_nonempty("XDG_STATE_HOME")
        .map(|dir| paths::expand(&dir))
        .unwrap_or_else(|| paths::home_dir().join(".local/state"))
        .join("zaribox")
}

/// Stable identifier derived from the canonical manifest path.
pub fn project_id(manifest_path: &Path) -> String {
    canonical_project_id(&paths::canonical(manifest_path))
}

pub(crate) fn canonical_project_id(path: &Path) -> String {
    sha256_hex(path.as_os_str().as_encoded_bytes())[..24].to_string()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ProjectRecord {
    pub schema_version: u32,
    pub project_id: String,
    pub config_path: PathBuf,
    pub container_name: String,
    pub backend: String,
    pub applied_identity_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_fields: Option<IdentityFields>,
    #[serde(default)]
    pub applied_packages: Vec<String>,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub image_digest: Option<String>,
    #[serde(default)]
    pub security_profile: Profile,
    pub created_at: String,
    pub updated_at: String,
    /// Unix time after which `cleanup` removes the container.
    #[serde(default)]
    pub expires_at: Option<f64>,
}

impl ProjectRecord {
    fn is_supported(&self) -> bool {
        self.schema_version == SCHEMA_VERSION
    }
}

/// Exclusive advisory lock on a project; released on drop.
#[derive(Debug)]
pub struct ProjectLock {
    _file: File,
}

/// Operation lease removed when dropped.
#[derive(Debug)]
pub struct Session {
    path: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct SessionRecord {
    schema_version: u32,
    operation_id: String,
    project_id: String,
    kind: String,
    started_at: f64,
    expires_at: f64,
}

#[derive(Clone, Debug)]
pub struct ProjectStore {
    pub project_id: String,
    root: PathBuf,
    state_path: PathBuf,
    lock_path: PathBuf,
}

impl ProjectStore {
    pub fn new(manifest_path: &Path) -> Self {
        Self::for_id(project_id(manifest_path))
    }

    pub(crate) fn for_canonical_path(path: &Path) -> Self {
        Self::for_id(canonical_project_id(path))
    }

    pub fn for_id(project_id: String) -> Self {
        let root = state_root();
        Self {
            state_path: root.join("projects").join(&project_id).join("state.json"),
            lock_path: root.join("locks").join(format!("{project_id}.lock")),
            project_id,
            root,
        }
    }

    pub fn load(&self) -> Result<Option<ProjectRecord>> {
        if !self.state_path.is_file() {
            return Ok(None);
        }
        let record = read_record(&self.state_path)
            .with_context(|| format!("invalid project state {}", self.state_path.display()))?;
        Ok(Some(record))
    }

    pub fn save(&self, record: &mut ProjectRecord) -> Result<()> {
        record.updated_at = timestamp();
        let json = serde_json::to_string_pretty(record)? + "\n";
        atomic_write(&self.state_path, &json)
    }

    fn identity_key_path(&self) -> PathBuf {
        self.lock_path.with_extension("identity-key")
    }

    pub(crate) fn identity_key(&self) -> Result<Option<IdentityKey>> {
        let path = self.identity_key_path();
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW | nix::libc::O_NOCTTY)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot open {}", path.display()));
            }
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.mode() & 0o777 == 0o600
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.len() == 32,
            "invalid private identity key {}",
            path.display()
        );
        let mut key = IdentityKey::default();
        (&file).read_exact(&mut key)?;
        Ok(Some(key))
    }

    /// Call only while holding this store's project lock. Publish a complete key
    /// atomically so read-only plans/status need not take a lock just to read it.
    pub(crate) fn ensure_identity_key(&self) -> Result<IdentityKey> {
        if let Some(key) = self.identity_key()? {
            return Ok(key);
        }
        let mut key = IdentityKey::default();
        File::open("/dev/urandom")?.read_exact(&mut key)?;
        let path = self.identity_key_path();
        let parent = path.parent().expect("key lives next to project lock");
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(&key)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(key)
    }

    pub fn clear(&self) -> Result<()> {
        remove_if_exists(&self.state_path)?;
        if let Some(dir) = self.state_path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        Ok(())
    }

    pub fn lock(&self, timeout: Duration) -> Result<ProjectLock> {
        lock_file(
            &self.lock_path,
            timeout,
            &format!("project lock {}", self.project_id),
        )
    }

    /// Record an in-flight operation; the lease is removed when dropped.
    pub fn begin_session(&self, operation_id: &str, kind: &str) -> Result<Session> {
        let started_at = unix_now();
        let record = SessionRecord {
            schema_version: SCHEMA_VERSION,
            operation_id: operation_id.into(),
            project_id: self.project_id.clone(),
            kind: kind.into(),
            started_at,
            expires_at: started_at + SESSION_LEASE.as_secs_f64(),
        };
        let path = sessions_dir(&self.root).join(format!("{operation_id}.json"));
        atomic_write(&path, &(serde_json::to_string_pretty(&record)? + "\n"))?;
        Ok(Session { path })
    }
}

pub(crate) fn runtime_lock_root() -> PathBuf {
    paths::env_nonempty("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| paths::home_dir().join(".local/state"))
        .join("zaribox/runtime-locks")
}

pub(crate) fn lock_runtime_name(root: &Path, name: &str, timeout: Duration) -> Result<ProjectLock> {
    let path = root.join(format!("{}.lock", sha256_hex(name)));
    lock_file(&path, timeout, &format!("runtime name lock '{name}'"))
}

fn lock_file(path: &Path, timeout: Duration, description: &str) -> Result<ProjectLock> {
    let start = Instant::now();
    let remaining = || timeout.saturating_sub(start.elapsed());
    let check_budget = || -> Result<()> {
        // A zero duration explicitly requests a single nonblocking attempt.
        if !timeout.is_zero() && remaining().is_zero() {
            bail!("timed out waiting for {description}");
        }
        Ok(())
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    check_budget()?;
    let file = OpenOptions::new()
        .read(true)
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW | nix::libc::O_NOCTTY)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    check_budget()?;
    let metadata = file
        .metadata()
        .with_context(|| format!("cannot inspect opened lock {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file(),
        "lock {} is not a regular file",
        path.display()
    );
    loop {
        check_budget()?;
        match file.try_lock() {
            Ok(()) => {
                check_budget()?;
                return Ok(ProjectLock { _file: file });
            }
            Err(TryLockError::WouldBlock) => {
                let remaining = remaining();
                if remaining.is_zero() {
                    bail!("timed out waiting for {description}");
                }
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
    }
}

fn read_record(path: &Path) -> Result<ProjectRecord> {
    let text = std::fs::read_to_string(path)?;
    let record: ProjectRecord = serde_json::from_str(&text)?;
    if !record.is_supported() {
        bail!("unsupported schema version {}", record.schema_version);
    }
    Ok(record)
}

/// Every readable project record, sorted by state path.
pub fn all_records() -> Vec<ProjectRecord> {
    paths::list_dir(&state_root().join("projects"), |_| true)
        .into_iter()
        .filter_map(|dir| read_record(&dir.join("state.json")).ok())
        .collect()
}

fn sessions_dir(root: &Path) -> PathBuf {
    root.join("sessions")
}

/// Remove expired operation leases, returning their operation ids.
pub fn cleanup_expired_sessions(now: f64) -> Vec<String> {
    paths::list_dir(&sessions_dir(&state_root()), |name| name.ends_with(".json"))
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let session: SessionRecord = serde_json::from_str(&text).ok()?;
            (session.expires_at <= now && std::fs::remove_file(&path).is_ok())
                .then_some(session.operation_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_1() {
        let mut key = IdentityKey::default();
        key[..20].fill(0x0b);
        assert_eq!(
            hex(&hmac_sha256(&key, &[b"Hi ", b"There"])),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn lock_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("regular");
        let lock = dir.path().join("link.lock");
        std::fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        assert!(lock_file(&lock, Duration::from_secs(1), "test lock").is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "untouched");
    }

    #[test]
    fn lock_refuses_a_fifo_without_waiting_for_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("named-pipe.lock");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                tx.send(lock_file(&fifo, Duration::from_millis(20), "test lock"))
                    .unwrap();
            });
            let result = rx.recv_timeout(Duration::from_millis(500));
            // Rescue a blocking open in the regression so the test can exit.
            let _reader = result.is_err().then(|| {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NONBLOCK)
                    .open(&fifo)
                    .unwrap()
            });
            if result.is_err() {
                let _ = rx.recv();
            }
            let error = result
                .expect("opening a lock file blocked on a FIFO")
                .err()
                .unwrap();
            assert!(error.to_string().contains("not a regular file"));
        });
    }

    fn manifest(image: &str) -> Manifest {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("box.yaml");
        std::fs::write(&path, format!("Image: {image}\n")).unwrap();
        crate::config::load(&path).unwrap()
    }

    #[test]
    fn identity_digest_tracks_recreate_inputs() {
        let base = manifest("archlinux");
        assert_eq!(identity_digest(&base), identity_digest(&base.clone()));
        assert_eq!(
            identity_digest(&base),
            identity_digest(&manifest("docker.io/library/archlinux:latest"))
        );
        assert_ne!(identity_digest(&base), identity_digest(&manifest("ubuntu")));
        let mut mounted = base.clone();
        mounted.home_mount = true;
        assert_ne!(identity_digest(&base), identity_digest(&mounted));
        let mut agent = base.clone();
        agent.kind = Some(crate::config::Kind::AgentBox);
        assert_ne!(identity_digest(&base), identity_digest(&agent));
        // Packages are reconciled in place and do not force recreation.
        let mut packages = base.clone();
        packages.packages = vec!["git".into()];
        assert_eq!(identity_digest(&base), identity_digest(&packages));
    }

    #[test]
    fn drift() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            package_drift(&s(&["git", "curl"]), &s(&["curl", "git"])),
            (vec![], vec![])
        );
        assert_eq!(
            package_drift(
                &s(&["zsh", "git", "curl", "zsh"]),
                &s(&["vim", "git", "vim", "jq"])
            ),
            (s(&["curl", "zsh"]), s(&["jq", "vim"]))
        );
    }

    #[test]
    fn atomic_write_keeps_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, "one").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn records_round_trip() {
        let record = ProjectRecord {
            schema_version: SCHEMA_VERSION,
            project_id: "abc".into(),
            config_path: "/x/box.yaml".into(),
            container_name: "box".into(),
            backend: "podman".into(),
            applied_identity_digest: "d".into(),
            applied_runtime_id: None,
            applied_fields: None,
            applied_packages: vec!["git".into()],
            image: "img".into(),
            image_digest: None,
            security_profile: Profile::Agent,
            created_at: timestamp(),
            updated_at: timestamp(),
            expires_at: Some(1.5),
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"security_profile\":\"agent\""));
        assert_eq!(
            serde_json::from_str::<ProjectRecord>(&json).unwrap(),
            record
        );
        assert_eq!(new_operation_id().len(), 32);
    }
}
