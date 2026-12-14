use super::desktop::CONTAINER_XAUTHORITY;
use std::cell::RefCell;
use std::path::Path;

use super::*;
use std::os::unix::fs::PermissionsExt;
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
        "container" => start_policy_response(args).unwrap_or_else(|| {
            if args.iter().any(|arg| arg.contains(LABEL_DESKTOP_SESSION)) {
                DesktopSession::default().runtime_label()
            } else {
                "box"
            }
        }),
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
fn desktop_session_mounts_only_the_selected_wayland_and_pulse_sockets() {
    let h = Harness::new(
        &[
            ("XDG_RUNTIME_DIR", "{root}/runtime"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path={root}/runtime/bus"),
        ],
        create_response,
    );
    std::fs::create_dir_all(h.path("runtime/pulse")).unwrap();
    let _bus = UnixListener::bind(h.path("runtime/bus")).unwrap();
    let _other = UnixListener::bind(h.path("runtime/wayland-0")).unwrap();
    let _wayland = UnixListener::bind(h.path("runtime/wayland-1")).unwrap();
    let _pulse = UnixListener::bind(h.path("runtime/pulse/native")).unwrap();
    let host = h.backend.session_host();
    let args = host
        .create_args(
            DesktopSession {
                graphics: true,
                audio: true,
            },
            &mut None,
        )
        .unwrap();
    assert_eq!(
        volumes(&args),
        [
            format!(
                "{}:/run/zaribox/wayland:ro,nodev,nosuid,noexec",
                h.path("runtime/wayland-1").display()
            ),
            format!(
                "{}:/run/zaribox/pulse:ro,nodev,nosuid,noexec",
                h.path("runtime/pulse/native").display()
            ),
        ]
    );
    for expected in [
        "WAYLAND_DISPLAY=/run/zaribox/wayland",
        "PULSE_SERVER=unix:/run/zaribox/pulse",
    ] {
        assert!(args.contains(&s(expected)), "{args:?}");
    }
    assert!(
        !args.iter().any(
            |a| a.starts_with("XDG_RUNTIME_DIR=") || a.starts_with("DBUS_SESSION_BUS_ADDRESS=")
        ),
        "{args:?}"
    );
    for (session, present, absent) in [
        (
            DesktopSession {
                graphics: true,
                audio: false,
            },
            "wayland",
            "pulse",
        ),
        (
            DesktopSession {
                graphics: false,
                audio: true,
            },
            "pulse",
            "wayland",
        ),
    ] {
        let mounts = volumes(&host.create_args(session, &mut None).unwrap());
        assert_eq!(mounts.len(), 1);
        assert!(mounts[0].contains(present) && !mounts[0].contains(absent));
    }
}

#[test]
fn desktop_create_does_not_share_session_sockets_by_default() {
    let h = Harness::new(
        &[
            ("XDG_RUNTIME_DIR", "{root}/runtime"),
            ("DISPLAY", ":0"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path={root}/runtime/bus"),
        ],
        create_response,
    );
    std::fs::create_dir_all(h.path("x11")).unwrap();
    std::fs::create_dir_all(h.path("runtime/pulse")).unwrap();
    let _x11 = UnixListener::bind(h.path("x11/X0")).unwrap();
    let _wayland = UnixListener::bind(h.path("runtime/wayland-0")).unwrap();
    let _pulse = UnixListener::bind(h.path("runtime/pulse/native")).unwrap();
    let home = h.path("home");
    h.backend
        .create(&CreateRequest {
            name: "box",
            image: "img",
            home_dir: home.to_str().unwrap(),
            home_mount: false,
            policy: &CreatePolicy::default(),
        })
        .unwrap();
    let create = h.find(&["podman", "create"]);
    assert!(
        !create.iter().any(|a| a.contains("/runtime")
            || a.contains("/x11")
            || a.contains("/host-home")
            || a.starts_with("DBUS_SESSION_BUS_ADDRESS=")),
        "{create:?}"
    );
}

#[test]
fn desktop_session_rejects_noncanonical_runtime_socket_selections() {
    for (wayland, pulse) in [
        ("bus", "unix:{root}/runtime/bus"),
        (
            "{root}/outside/wayland-0",
            "unix:{root}/outside/pulse/native",
        ),
        ("wayland-0", "unix:{root}/runtime/pulse/native"),
        (
            "{root}/runtime/./wayland-0",
            "unix:{root}/runtime/pulse/../bus",
        ),
    ] {
        let h = Harness::new(
            &[
                ("XDG_RUNTIME_DIR", "{root}/runtime"),
                ("WAYLAND_DISPLAY", wayland),
                ("PULSE_SERVER", pulse),
            ],
            create_response,
        );
        std::fs::create_dir_all(h.path("outside/pulse")).unwrap();
        std::fs::create_dir_all(h.path("runtime")).unwrap();
        let _bus = UnixListener::bind(h.path("runtime/bus")).unwrap();
        let _outside = UnixListener::bind(h.path("outside/wayland-0")).unwrap();
        let _pulse = UnixListener::bind(h.path("outside/pulse/native")).unwrap();
        std::os::unix::fs::symlink("bus", h.path("runtime/wayland-0")).unwrap();
        std::os::unix::fs::symlink("../outside/pulse", h.path("runtime/pulse")).unwrap();
        let args = h
            .backend
            .session_host()
            .create_args(
                DesktopSession {
                    graphics: true,
                    audio: true,
                },
                &mut None,
            )
            .unwrap();
        assert!(volumes(&args).is_empty(), "{args:?}");
    }
}

#[test]
fn desktop_session_excludes_the_configured_bus_even_at_a_conventional_path() {
    let h = Harness::new(
        &[
            ("XDG_RUNTIME_DIR", "{root}/runtime"),
            ("WAYLAND_DISPLAY", "{root}/runtime/wayland-0"),
            ("PULSE_SERVER", "unix:{root}/runtime/pulse/native"),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:abstract=unused;unix:guid=example,path={root}/runtime/wayland%2D0",
            ),
        ],
        create_response,
    );
    std::fs::create_dir_all(h.path("runtime/pulse")).unwrap();
    let _bus = UnixListener::bind(h.path("runtime/wayland-0")).unwrap();
    let _pulse = UnixListener::bind(h.path("runtime/pulse/native")).unwrap();
    let host = h.backend.session_host();
    assert!(host.wayland(&h.path("runtime")).is_none());
    assert_eq!(
        host.pulse(&h.path("runtime")),
        Some(h.path("runtime/pulse/native"))
    );
}

#[test]
fn running_only_exec_does_not_start_or_provision_after_a_stop() {
    let h = Harness::new(&[], |args| {
        assert_eq!(args, v(&["podman", "exec", "--user", "0", "box", "true"]));
        Output {
            exit_code: 125,
            stderr: "container is not running".into(),
            ..Output::default()
        }
    });
    let error = h
        .backend
        .exec(
            "box",
            &v(&["true"]),
            &ExecOptions {
                agent: Some(false),
                running_only: true,
                check: true,
                ..ExecOptions::default()
            },
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("container is not running"),
        "{error:#}"
    );
    assert_eq!(h.log.borrow().len(), 1);
}

#[test]
fn desktop_session_rejects_hard_links_to_the_session_bus() {
    let h = Harness::new(&[("XDG_RUNTIME_DIR", "{root}/runtime")], create_response);
    std::fs::create_dir_all(h.path("runtime/pulse")).unwrap();
    let _bus = UnixListener::bind(h.path("runtime/bus")).unwrap();
    for path in ["runtime/wayland-0", "runtime/pulse/native"] {
        std::fs::hard_link(h.path("runtime/bus"), h.path(path)).unwrap();
    }
    let args = h
        .backend
        .session_host()
        .create_args(
            DesktopSession {
                graphics: true,
                audio: true,
            },
            &mut None,
        )
        .unwrap();
    assert!(volumes(&args).is_empty(), "{args:?}");
}

fn test_xauth_record(family: u16, host: &[u8], number: &[u8], cookie: u8) -> Vec<u8> {
    let mut bytes = family.to_be_bytes().to_vec();
    for field in [host, number, b"MIT-MAGIC-COOKIE-1", &[cookie; 16]] {
        bytes.extend((field.len() as u16).to_be_bytes());
        bytes.extend(field);
    }
    bytes
}

#[test]
fn desktop_xauthority_uses_kernel_hostname_not_shell_hostname() {
    let h = Harness::new(
        &[
            ("HOSTNAME", "stale-shell-hostname"),
            ("XAUTHORITY", "{root}/cookie"),
        ],
        create_response,
    );
    let runtime = h.path("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let kernel = std::fs::read("/proc/sys/kernel/hostname").unwrap();
    let input = [
        test_xauth_record(256, b"stale-shell-hostname", b"4", 1),
        test_xauth_record(256, kernel.strip_suffix(b"\n").unwrap(), b"4", 2),
    ]
    .concat();
    std::fs::write(h.path("cookie"), input).unwrap();
    let snapshot = h
        .backend
        .session_host()
        .xauthority_snapshot(&runtime, "4")
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read(snapshot.path().join("xauthority")).unwrap(),
        test_xauth_record(65535, b"", b"4", 2)
    );
}

#[test]
fn desktop_create_mounts_home_and_x11() {
    let h = Harness::new(
        &[
            ("DISPLAY", ":0.1"),
            ("XAUTHORITY", "{root}/cookie"),
            ("XAUTHLOCALHOSTNAME", "local-x11"),
            ("XDG_RUNTIME_DIR", "{root}/runtime"),
        ],
        create_response,
    );
    let input = [
        test_xauth_record(256, b"other-host", b"0", 1),
        test_xauth_record(256, b"local-x11", b"1", 2),
        test_xauth_record(0, b"local-x11", b"0", 3),
        test_xauth_record(65535, b"", b"", 4),
        test_xauth_record(256, b"local-x11", b"0", 5),
    ]
    .concat();
    std::fs::write(h.path("cookie"), input).unwrap();
    std::fs::create_dir_all(h.path("runtime")).unwrap();
    std::fs::set_permissions(h.path("runtime"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(h.path("x11")).unwrap();
    let _x11 = UnixListener::bind(h.path("x11/X0")).unwrap();
    let _other_x11 = UnixListener::bind(h.path("x11/X1")).unwrap();
    let home = h.path("box-home").display().to_string();
    let request = CreateRequest {
        name: "box",
        image: "archlinux",
        home_dir: &home,
        home_mount: true,
        policy: &CreatePolicy {
            desktop_session: DesktopSession {
                graphics: true,
                audio: false,
            },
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
    assert_eq!(
        h.log
            .borrow()
            .iter()
            .filter(|args| args[1] == "start")
            .count(),
        1
    );
    let create = h.find(&["podman", "create"]);
    let mounts = volumes(&create);
    let host_home = h.path("host-home").display().to_string();
    let x11 = h.path("x11").display().to_string();

    assert!(mounts.contains(&format!("{host_home}:{host_home}:rw")));
    assert!(mounts.contains(&format!("{home}:{home}:rslave")));
    assert!(
        mounts.contains(&format!(
            "{x11}/X0:{X11_SOCKET_DIR}/X0:ro,nodev,nosuid,noexec"
        )),
        "{mounts:?}"
    );
    assert!(
        !mounts
            .iter()
            .any(|m| m.starts_with(&format!("{x11}:")) || m.contains("/X1"))
    );
    let suffix = format!(":{CONTAINER_XAUTHORITY}:ro,nodev,nosuid,noexec");
    let snapshot = Path::new(mounts.iter().find_map(|m| m.strip_suffix(&suffix)).unwrap());
    assert_ne!(snapshot, h.path("cookie"));
    assert_eq!(
        std::fs::read(snapshot).unwrap(),
        test_xauth_record(65535, b"", b"0", 5)
    );
    assert_eq!(
        snapshot.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        snapshot
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(create.contains(&s("DISPLAY=:0.1")));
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
fn start_reports_failures() {
    let h = Harness::new(&[], |args| {
        if args.starts_with(&v(&["podman", "start"])) {
            Output {
                exit_code: 125,
                stderr: s("crun: boom\n"),
                ..Output::default()
            }
        } else {
            Output {
                stdout: DesktopSession::default().runtime_label().into(),
                ..Output::default()
            }
        }
    });
    let error = h.backend.start_with("box", None).unwrap_err();
    assert_eq!(error.to_string(), "podman start failed: crun: boom");
}

#[test]
fn desktop_exec_uses_created_session_environment_not_current_host_session() {
    let h = Harness::new(&[("XDG_RUNTIME_DIR", "{root}/runtime")], |args| Output {
        stdout: if args.iter().any(|arg| arg.contains(LABEL_DESKTOP_SESSION)) {
            s("sockets-v1:graphics")
        } else {
            start_policy_response(args).unwrap_or_default().into()
        },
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
    assert!(!exec.contains(&s("--env")), "{exec:?}");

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
        if args.last().is_some_and(|v| v.starts_with("getent passwd")) {
            return Output {
                exit_code: 1,
                ..Output::default()
            };
        }
        let stdout = if args[1] == "inspect" && args[3].contains(".Mounts") {
            format!("{parent}\t/run/host/p\n")
        } else if args[1] == "inspect" && args[3].contains(LABEL_DESKTOP_SESSION) {
            DesktopSession::default().runtime_label().into()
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
    assert_eq!(
        h.log
            .borrow()
            .iter()
            .filter(|args| args[1] == "start")
            .count(),
        1
    );
    assert!(
        h.log
            .borrow()
            .iter()
            .any(|args| args.last().unwrap().contains("useradd -M"))
    );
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
