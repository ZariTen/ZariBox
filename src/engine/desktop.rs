//! Resolve desktop socket mounts and per-display Xauthority credentials.

use super::*;
use crate::paths;
use anyhow::Context;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const X11_SOCKET_DIR: &str = "/tmp/.X11-unix";
const RUNTIME_DIR_ROOT: &str = "/run/user";
pub(super) const CONTAINER_XAUTHORITY: &str = "/run/zaribox/xauthority";
const CONTAINER_WAYLAND: &str = "/run/zaribox/wayland";
const CONTAINER_PULSE: &str = "/run/zaribox/pulse";
const XAUTH_MAX_BYTES: u64 = 1024 * 1024;
const XAUTH_LOCAL: u16 = 256;
const XAUTH_WILD: u16 = 65535;
const XAUTH_MIT: &[u8] = b"MIT-MAGIC-COOKIE-1";

impl DesktopSession {
    pub(crate) fn runtime_label(self) -> &'static str {
        match (self.graphics, self.audio) {
            (false, false) => "sockets-v1:off",
            (true, false) => "sockets-v1:graphics",
            (false, true) => "sockets-v1:audio",
            (true, true) => "sockets-v1:graphics,audio",
        }
    }

    pub(super) fn from_runtime_label(label: &str) -> Option<Self> {
        [
            Self::default(),
            Self {
                graphics: true,
                audio: false,
            },
            Self {
                graphics: false,
                audio: true,
            },
            Self {
                graphics: true,
                audio: true,
            },
        ]
        .into_iter()
        .find(|session| session.runtime_label() == label)
    }
}

/// Resolve only the host endpoints selected at container creation.
pub(super) struct SessionHost<'a> {
    pub(super) env: &'a dyn Env,
    pub(super) x11_dir: &'a Path,
    pub(super) uid: u32,
}

fn decimal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Xauthority stores a big-endian family followed by four counted byte strings.
fn display_cookie(mut entries: &[u8], number: &[u8], hostname: &[u8]) -> Option<Vec<u8>> {
    fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
        let (len, rest) = input.split_first_chunk::<2>()?;
        let (value, rest) = rest.split_at_checked(u16::from_be_bytes(*len).into())?;
        *input = rest;
        Some(value)
    }

    let mut selected = None;
    while !entries.is_empty() {
        let (family, rest) = entries.split_first_chunk::<2>()?;
        entries = rest;
        let address = field(&mut entries)?;
        let display = field(&mut entries)?;
        let protocol = field(&mut entries)?;
        let data = field(&mut entries)?;
        if selected.is_none()
            && display == number
            && protocol == XAUTH_MIT
            && data.len() == 16
            && match u16::from_be_bytes(*family) {
                XAUTH_LOCAL => !hostname.is_empty() && address == hostname,
                XAUTH_WILD => true,
                _ => false,
            }
        {
            // The container's hostname differs from the host's. Only rewrite
            // the selected display's cookie, retaining its exact number.
            let mut record = XAUTH_WILD.to_be_bytes().to_vec();
            for part in [&[][..], display, protocol, data] {
                record.extend((part.len() as u16).to_be_bytes());
                record.extend(part);
            }
            selected = Some(record);
        }
    }
    selected
}

impl SessionHost<'_> {
    fn runtime_directory(&self) -> PathBuf {
        match self.env.var_nonempty("XDG_RUNTIME_DIR") {
            Some(configured) => PathBuf::from(configured.trim()),
            None => Path::new(RUNTIME_DIR_ROOT).join(self.uid.to_string()),
        }
    }

    fn only_socket(dir: &Path, matches: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let mut sockets = paths::list_dir(dir, matches)
            .into_iter()
            .filter(|p| paths::is_socket(p));
        let first = sockets.next()?;
        sockets.next().is_none().then_some(first)
    }

    fn x11(&self) -> Option<(String, PathBuf, String)> {
        let suffix = if let Some(display) = self.env.var_nonempty("DISPLAY") {
            let display = display.trim();
            display
                .strip_prefix(':')
                .or_else(|| display.strip_prefix("unix:"))
                .or_else(|| display.strip_prefix("unix/:"))?
                .to_owned()
        } else {
            let socket = Self::only_socket(self.x11_dir, |name| {
                name.strip_prefix('X').is_some_and(decimal)
            })?;
            socket.file_name()?.to_str()?.strip_prefix('X')?.to_owned()
        };
        let (display, screen) = suffix.split_once('.').unwrap_or((&suffix, "0"));
        if !decimal(display) || !decimal(screen) {
            return None;
        }
        // X11 clients normalize numeric display identifiers when connecting.
        let display = display.parse::<u32>().ok()?;
        let file = format!("X{display}");
        let socket = self.x11_dir.join(&file);
        let display = if suffix.contains('.') {
            format!(":{display}.{screen}")
        } else {
            format!(":{display}")
        };
        self.direct_socket(&self.runtime_directory(), &socket)
            .then_some((display, socket, file))
    }

    // Never resolve a socket alias into a mount. Reject hard links and, as an
    // extra check, any inode also reachable through a known bus path.
    fn direct_socket(&self, runtime: &Path, socket: &Path) -> bool {
        let Ok(metadata) = socket.symlink_metadata() else {
            return false;
        };
        if !metadata.file_type().is_socket()
            || metadata.nlink() != 1
            || !socket
                .canonicalize()
                .is_ok_and(|path| path.as_os_str() == socket.as_os_str())
        {
            return false;
        }
        let same_socket = |path: &Path| {
            path.metadata().is_ok_and(|bus| {
                bus.file_type().is_socket()
                    && bus.dev() == metadata.dev()
                    && bus.ino() == metadata.ino()
            })
        };
        if runtime.is_absolute() && same_socket(&runtime.join("bus")) {
            return false;
        }
        !self
            .env
            .var_nonempty("DBUS_SESSION_BUS_ADDRESS")
            .is_some_and(|addresses| {
                addresses
                    .split(';')
                    .filter_map(|address| address.strip_prefix("unix:"))
                    .flat_map(|address| address.split(','))
                    .filter_map(|option| option.strip_prefix("path="))
                    .any(|path| {
                        // D-Bus encodes bytes as %xx, including separators inside a path.
                        fn decode(path: &str) -> Option<Vec<u8>> {
                            let mut input = path.bytes();
                            let mut bytes = Vec::new();
                            while let Some(byte) = input.next() {
                                bytes.push(if byte == b'%' {
                                    let hi = (input.next()? as char).to_digit(16)?;
                                    let lo = (input.next()? as char).to_digit(16)?;
                                    (hi * 16 + lo) as u8
                                } else {
                                    byte
                                });
                            }
                            Some(bytes)
                        }
                        decode(path).is_some_and(|bytes| {
                            let path = Path::new(std::ffi::OsStr::from_bytes(&bytes));
                            path.is_absolute() && same_socket(path)
                        })
                    })
            })
    }

    pub(super) fn wayland(&self, runtime: &Path) -> Option<PathBuf> {
        let conventional = |name: &str| name.strip_prefix("wayland-").is_some_and(decimal);
        if let Some(configured) = self.env.var_nonempty("WAYLAND_DISPLAY") {
            let path = Path::new(configured.trim());
            let name = path.file_name()?.to_str()?;
            let socket = runtime.join(name);
            if !conventional(name)
                || (path.as_os_str() != name && path.as_os_str() != socket.as_os_str())
            {
                return None;
            }
            return self.direct_socket(runtime, &socket).then_some(socket);
        }
        let mut sockets = paths::list_dir(runtime, conventional)
            .into_iter()
            .filter(|path| self.direct_socket(runtime, path));
        let first = sockets.next()?;
        sockets.next().is_none().then_some(first)
    }

    pub(super) fn pulse(&self, runtime: &Path) -> Option<PathBuf> {
        let socket = runtime.join("pulse/native");
        if let Some(server) = self.env.var_nonempty("PULSE_SERVER")
            && Path::new(server.trim().strip_prefix("unix:")?).as_os_str() != socket.as_os_str()
        {
            return None;
        }
        self.direct_socket(runtime, &socket).then_some(socket)
    }

    fn xauthority(&self) -> Option<PathBuf> {
        let path = match self.env.var_nonempty("XAUTHORITY") {
            Some(path) => PathBuf::from(path),
            None => PathBuf::from(self.env.var_nonempty("HOME")?).join(".Xauthority"),
        };
        path.is_file().then_some(path)
    }

    fn bind(args: &mut Vec<String>, source: &Path, target: &str) -> Result<()> {
        let source = source
            .to_str()
            .context("desktop session endpoint is not UTF-8")?;
        ensure!(
            !source.contains(':'),
            "desktop session endpoint contains ':'"
        );
        // Do not relabel host desktop services, even when workspace relabeling is enabled.
        args.extend(volume_args(source, target, "ro,nodev,nosuid,noexec"));
        Ok(())
    }

    pub(super) fn xauthority_snapshot(
        &self,
        runtime: &Path,
        number: &str,
    ) -> Result<Option<tempfile::TempDir>> {
        let Some(source) = self.xauthority() else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        std::fs::File::open(&source)
            .and_then(|file| file.take(XAUTH_MAX_BYTES + 1).read_to_end(&mut bytes))
            .with_context(|| format!("cannot read Xauthority file {}", source.display()))?;
        ensure!(
            bytes.len() as u64 <= XAUTH_MAX_BYTES,
            "Xauthority file is too large"
        );
        let hostname = self
            .env
            .var_nonempty("XAUTHLOCALHOSTNAME")
            .map(String::into_bytes)
            .or_else(|| {
                std::fs::read("/proc/sys/kernel/hostname")
                    .ok()
                    .map(|mut bytes| {
                        if bytes.last() == Some(&b'\n') {
                            bytes.pop();
                        }
                        bytes
                    })
            })
            .unwrap_or_default();
        let Some(record) = display_cookie(&bytes, number.as_bytes(), &hostname) else {
            return Ok(None);
        };
        ensure!(
            runtime
                .canonicalize()
                .is_ok_and(|path| path.as_os_str() == runtime.as_os_str())
                && runtime.metadata().is_ok_and(|meta| meta.is_dir()
                    && meta.uid() == nix::unistd::getuid().as_raw()
                    && meta.mode() & 0o777 == 0o700),
            "a canonical, private runtime directory is required for the X11 credential snapshot"
        );
        let snapshot = tempfile::Builder::new()
            .prefix("zaribox-xauth-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(runtime)
            .context("cannot create private X11 credential directory")?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(snapshot.path().join("xauthority"))
            .context("cannot create X11 credential snapshot")?;
        file.write_all(&record)
            .context("cannot write X11 credential snapshot")?;
        Ok(Some(snapshot))
    }

    pub(super) fn create_args(
        &self,
        session: DesktopSession,
        snapshot: &mut Option<tempfile::TempDir>,
    ) -> Result<Vec<String>> {
        let mut args = Vec::new();
        let mut env = StringMap::new();
        let runtime = self.runtime_directory();
        if session.graphics {
            if let Some((display, socket, file)) = self.x11() {
                Self::bind(&mut args, &socket, &format!("{X11_SOCKET_DIR}/{file}"))?;
                *snapshot = self.xauthority_snapshot(&runtime, &file[1..])?;
                env.insert(s("DISPLAY"), display);
                env.insert(s("XDG_SESSION_TYPE"), s("x11"));
                if let Some(snapshot) = snapshot {
                    Self::bind(
                        &mut args,
                        &snapshot.path().join("xauthority"),
                        CONTAINER_XAUTHORITY,
                    )?;
                    env.insert(s("XAUTHORITY"), s(CONTAINER_XAUTHORITY));
                }
            }
            if let Some(socket) = self.wayland(&runtime) {
                Self::bind(&mut args, &socket, CONTAINER_WAYLAND)?;
                env.insert(s("WAYLAND_DISPLAY"), s(CONTAINER_WAYLAND));
                env.insert(s("XDG_SESSION_TYPE"), s("wayland"));
            }
        }
        if session.audio
            && let Some(socket) = self.pulse(&runtime)
        {
            Self::bind(&mut args, &socket, CONTAINER_PULSE)?;
            env.insert(s("PULSE_SERVER"), format!("unix:{CONTAINER_PULSE}"));
        }
        args.extend(env_args(&env));
        Ok(args)
    }
}
