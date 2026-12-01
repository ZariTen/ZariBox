//! MCP (Model Context Protocol) stdio server exposing AgentBox tools.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout and implements the
//! subset MCP clients use: `initialize`, `ping`, `tools/list`, `tools/call`.
//! Tools only operate on versioned AgentBox manifests inside the project root
//! (`$ZARIBOX_MCP_ROOT`, default: the working directory).

use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{self, Manifest, StringMap};
use crate::paths;
use crate::process::Deadline;
use crate::service::{Access, DEFAULT_LOCK_TIMEOUT, EnsureOptions, ExecRequest, Service};
use crate::state;

const OUTPUT_LIMIT: usize = 1024 * 1024;
const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(900);
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(300);
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Use zaribox_validate to check a manifest and zaribox_plan to preview \
changes, then zaribox_create to create or update the AgentBox. Use zaribox_status to inspect \
state and zaribox_exec for bounded, non-interactive work. Destructive reconciliation requires \
allow_destructive=true. Removal requires confirm=true and preserves the dedicated home \
directory. Use zaribox_cleanup to remove expired AgentBoxes under ZARIBOX_MCP_ROOT and \
stale operation leases. Tools only accept versioned AgentBox manifests inside ZARIBOX_MCP_ROOT; desktop \
boxes, host-home access, interactive shells, and root command execution are intentionally \
unavailable. A target is either an AgentBox name or a manifest path inside the project root.";

// ---------------------------------------------------------------------------
// Tool arguments

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestArgs {
    manifest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    manifest: String,
    #[serde(default)]
    allow_destructive: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetArgs {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArgs {
    target: String,
    argv: Vec<String>,
    /// Seconds; defaults to 300 (capped at the server maximum).
    timeout: Option<f64>,
    workdir: Option<String>,
    #[serde(default)]
    env: StringMap,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveArgs {
    target: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

struct ToolSpec {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// (read_only, destructive, idempotent, open_world)
    hints: (bool, bool, bool, bool),
    schema: fn() -> Value,
}

fn string_prop(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

const MANIFEST_DESC: &str = "YAML manifest path relative to the project root";
const TARGET_DESC: &str = "AgentBox name or manifest path inside the project root";

const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "zaribox_validate",
        title: "Validate AgentBox Manifest",
        description: "Validate an AgentBox manifest without creating or changing anything. \
            Checks its schema, image, mounts, resource limits, and security policy, and returns \
            the resolved manifest path, container name, image, and security profile.",
        hints: (true, false, true, false),
        schema: || {
            json!({ "type": "object", "properties": { "manifest": string_prop(MANIFEST_DESC) },
                    "required": ["manifest"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_plan",
        title: "Plan AgentBox Changes",
        description: "Preview every action needed to create or update an AgentBox. Makes no \
            changes. `requires_force` tells whether zaribox_create needs allow_destructive=true.",
        hints: (true, false, true, false),
        schema: || {
            json!({ "type": "object", "properties": { "manifest": string_prop(MANIFEST_DESC) },
                    "required": ["manifest"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_create",
        title: "Create or Update AgentBox",
        description: "Create a missing AgentBox or reconcile an existing one with its manifest; \
            the dedicated home directory persists. Keep allow_destructive false unless a prior \
            plan reports requires_force and the change is intentional.",
        hints: (false, true, true, true),
        schema: || {
            json!({ "type": "object", "properties": {
                        "manifest": string_prop(MANIFEST_DESC),
                        "allow_destructive": { "type": "boolean", "default": false } },
                    "required": ["manifest"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_status",
        title: "Inspect AgentBox Status",
        description: "Report configuration and runtime state for a managed AgentBox: existence, \
            image, security profile, expiry, configuration sync, and package drift.",
        hints: (true, false, true, false),
        schema: || {
            json!({ "type": "object", "properties": { "target": string_prop(TARGET_DESC) },
                    "required": ["target"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_exec",
        title: "Execute Command in AgentBox",
        description: "Run a bounded, non-interactive command as the AgentBox user. Pass the \
            executable and each argument separately in argv; shell syntax is not interpreted. \
            Output is capped at 1 MiB. Root execution and interactive sessions are unavailable.",
        hints: (false, true, false, true),
        schema: || {
            json!({ "type": "object", "properties": {
                        "target": string_prop(TARGET_DESC),
                        "argv": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                        "timeout": { "type": "number", "default": 300,
                                     "description": "Seconds for locks, runtime startup and command output; bounded by ZARIBOX_MCP_MAX_TIMEOUT" },
                        "workdir": string_prop("Working directory inside the container"),
                        "env": { "type": "object", "additionalProperties": { "type": "string" } } },
                    "required": ["target", "argv"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_remove",
        title: "Remove AgentBox",
        description: "Remove a managed AgentBox while preserving its home directory. Requires \
            confirm=true.",
        hints: (false, true, true, false),
        schema: || {
            json!({ "type": "object", "properties": {
                        "target": string_prop(TARGET_DESC),
                        "confirm": { "type": "boolean", "default": false } },
                    "required": ["target"], "additionalProperties": false })
        },
    },
    ToolSpec {
        name: "zaribox_list",
        title: "List Project AgentBoxes",
        description: "List managed agent-profile boxes whose manifests are inside the project \
            root, with runtime state, image, digest, and expiry.",
        hints: (true, false, true, false),
        schema: || json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    },
    ToolSpec {
        name: "zaribox_cleanup",
        title: "Cleanup Expired AgentBoxes",
        description: "Remove expired AgentBoxes whose manifests lie under ZARIBOX_MCP_ROOT, and \
            clear stale operation leases. Matches CLI `zaribox cleanup` but never touches boxes \
            outside the project root or desktop profiles. Preserves dedicated home directories. \
            Returns `{ \"removed\": [names_or_lease_ids...] }` (empty when nothing was due). \
            Partial failures set isError and include an errors list alongside removed.",
        hints: (false, true, true, false),
        schema: || json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    },
];

fn tool_descriptors() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|tool| {
            let (read_only, destructive, idempotent, open_world) = tool.hints;
            json!({
                "name": tool.name,
                "title": tool.title,
                "description": tool.description,
                "inputSchema": (tool.schema)(),
                "annotations": {
                    "readOnlyHint": read_only,
                    "destructiveHint": destructive,
                    "idempotentHint": idempotent,
                    "openWorldHint": open_world,
                },
            })
        })
        .collect()
}

fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T> {
    let args = if args.is_null() { json!({}) } else { args };
    serde_json::from_value(args).context("invalid tool arguments")
}

// ---------------------------------------------------------------------------
// Project-scoped facade

pub struct Tools {
    service: Service,
    root: PathBuf,
    max_timeout: Duration,
}

impl Tools {
    pub fn new(
        service: Service,
        root: Option<PathBuf>,
        max_timeout: Option<Duration>,
    ) -> Result<Self> {
        let root = match root {
            Some(root) => root,
            None => match paths::env_nonempty("ZARIBOX_MCP_ROOT") {
                Some(dir) => paths::expand(&dir),
                None => {
                    std::env::current_dir().context("cannot determine the current directory")?
                }
            },
        };
        let root = paths::canonical(&root);
        ensure!(
            root.is_dir(),
            "MCP project root does not exist: {}",
            root.display()
        );
        let max_timeout = match max_timeout {
            Some(timeout) => timeout,
            None => match paths::env_nonempty("ZARIBOX_MCP_MAX_TIMEOUT") {
                Some(raw) => raw
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|secs| *secs > 0.0)
                    .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
                    .context("ZARIBOX_MCP_MAX_TIMEOUT must be a positive number of seconds")?,
                None => DEFAULT_MAX_TIMEOUT,
            },
        };
        ensure!(
            !max_timeout.is_zero(),
            "the maximum timeout must be positive"
        );
        Ok(Self {
            service,
            root,
            max_timeout,
        })
    }

    /// Resolve an existing literal path relative to the configured root.
    fn manifest_path(&self, path: &Path) -> Result<PathBuf> {
        let joined = self.root.join(path);
        let canonical = std::fs::canonicalize(&joined);
        let resolved = canonical
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| paths::canonical(&joined));
        ensure!(
            resolved.starts_with(&self.root),
            "path is outside the MCP project root '{}': {}",
            self.root.display(),
            resolved.display()
        );
        ensure!(
            canonical.is_ok() && resolved.is_file(),
            "manifest not found: {}",
            joined.display()
        );
        Ok(resolved)
    }

    fn load_agent_file(&self, resolved: &Path) -> Result<Manifest> {
        // Verify the opened object before reading it: a pathname can change
        // between canonicalization and open. O_PATH doesn't open a device or
        // block on a FIFO if another process replaces the file.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_NOFOLLOW)
            .open(resolved)
            .with_context(|| format!("cannot open manifest {}", resolved.display()))?;
        let fd_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        ensure!(
            file.metadata()?.is_file() && std::fs::canonicalize(&fd_path)? == resolved,
            "manifest path changed during resolution: {}",
            resolved.display()
        );
        let text = std::fs::read_to_string(&fd_path)
            .with_context(|| format!("cannot read manifest {}", resolved.display()))?;
        let manifest = config::parse(&text, resolved)?;
        Service::check_agent_manifest(&manifest)?;
        Ok(manifest)
    }

    /// Paths are literal: no shell expansion or implicit extension. Names are
    /// matched against scoped state, never against files in the server's CWD.
    fn agent_manifest(&self, target: &str, manifest: bool) -> Result<Manifest> {
        ensure!(
            !target.is_empty(),
            "manifest path or AgentBox name is required"
        );
        let direct = Path::new(target);
        if manifest
            || !config::is_name(target)
            || matches!(
                direct.extension().and_then(|e| e.to_str()),
                Some("yaml" | "yml")
            )
            || self.root.join(direct).symlink_metadata().is_ok()
        {
            return self.load_agent_file(&self.manifest_path(direct)?);
        }
        let mut matches = state::all_records()
            .into_iter()
            .filter(|record| {
                record.container_name == target && Service::agent_record_in(record, &self.root)
            })
            .map(|record| record.config_path)
            .filter(|path| path.is_file());
        let path = matches
            .next()
            .with_context(|| format!("no AgentBox named '{target}' under the MCP project root"))?;
        ensure!(
            matches.next().is_none(),
            "ambiguous AgentBox name '{target}'; use a manifest path"
        );
        let manifest = self.load_agent_file(&path)?;
        ensure!(
            manifest.name == target,
            "manifest no longer describes AgentBox '{target}'; use its path"
        );
        Ok(manifest)
    }

    /// Dispatch a tool call; the result is always a JSON object.
    pub fn call(&self, name: &str, args: Value) -> Result<Value> {
        let value = match name {
            "zaribox_validate" => {
                let args: ManifestArgs = parse_args(args)?;
                let manifest = self.agent_manifest(&args.manifest, true)?;
                serde_json::to_value(Service::validate_loaded(&manifest))?
            }
            "zaribox_plan" => {
                let args: ManifestArgs = parse_args(args)?;
                let manifest = self.agent_manifest(&args.manifest, true)?;
                serde_json::to_value(self.service.plan_loaded(&manifest, Access::AgentOnly)?)?
            }
            "zaribox_create" => {
                let args: CreateArgs = parse_args(args)?;
                let manifest = self.agent_manifest(&args.manifest, true)?;
                let options = EnsureOptions {
                    force: args.allow_destructive,
                    ..EnsureOptions::default()
                };
                serde_json::to_value(self.service.ensure_loaded(
                    &manifest,
                    options,
                    Access::AgentOnly,
                )?)?
            }
            "zaribox_status" => {
                let args: TargetArgs = parse_args(args)?;
                let config = self.agent_manifest(&args.target, false)?;
                serde_json::to_value(self.service.status_loaded(&config, Access::AgentOnly)?)?
            }
            "zaribox_exec" => {
                let args: ExecArgs = parse_args(args)?;
                ensure!(
                    !args.argv.is_empty(),
                    "argv must contain at least one argument"
                );
                let timeout = match args.timeout {
                    Some(secs) => Duration::try_from_secs_f64(secs).ok(),
                    None => Some(DEFAULT_EXEC_TIMEOUT.min(self.max_timeout)),
                };
                let timeout = timeout
                    .filter(|t| !t.is_zero() && *t <= self.max_timeout)
                    .with_context(|| {
                        format!(
                            "timeout must be between 0 and {} seconds",
                            self.max_timeout.as_secs_f64()
                        )
                    })?;
                let deadline = Deadline::new(timeout);
                let config = self.agent_manifest(&args.target, false)?;
                let request = ExecRequest {
                    argv: args.argv,
                    timeout,
                    max_output: OUTPUT_LIMIT,
                    as_root: false,
                    workdir: args.workdir,
                    env: args.env,
                };
                serde_json::to_value(self.service.exec_loaded(&config, request, deadline)?)?
            }
            "zaribox_remove" => {
                let args: RemoveArgs = parse_args(args)?;
                ensure!(args.confirm, "remove requires confirm=true");
                let config = self.agent_manifest(&args.target, false)?;
                serde_json::to_value(self.service.destroy_loaded(
                    &config,
                    DEFAULT_LOCK_TIMEOUT,
                    Access::AgentOnly,
                )?)?
            }
            "zaribox_list" => {
                let _: NoArgs = parse_args(args)?;
                let boxes = self.service.list_agents_in(&self.root)?;
                // Structured tool results must be objects.
                json!({ "result": boxes })
            }
            "zaribox_cleanup" => {
                let _: NoArgs = parse_args(args)?;
                serde_json::to_value(self.service.cleanup_in(&self.root))?
            }
            other => bail!("unknown tool: {other}"),
        };
        Ok(value)
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC transport

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct CallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

impl Tools {
    fn tool_result(&self, params: Value) -> std::result::Result<Value, (i64, String)> {
        let params: CallParams =
            serde_json::from_value(params).map_err(|e| (-32602, format!("invalid params: {e}")))?;
        if !TOOLS.iter().any(|t| t.name == params.name) {
            return Err((-32602, format!("unknown tool: {}", params.name)));
        }
        Ok(match self.call(&params.name, params.arguments) {
            Ok(value) => json!({
                "content": [{ "type": "text", "text": value.to_string() }],
                "structuredContent": value,
                "isError": params.name == "zaribox_cleanup" && value.get("errors").is_some(),
            }),
            Err(error) => json!({
                "content": [{ "type": "text", "text": format!("{error:#}") }],
                "isError": true,
            }),
        })
    }

    /// Handle one JSON-RPC message; notifications produce no response.
    pub fn handle(&self, line: &str) -> Option<Value> {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => {
                return Some(rpc_error(
                    Value::Null,
                    -32700,
                    format!("parse error: {error}"),
                ));
            }
        };
        let id = request.id?;
        let response = match request.method.as_str() {
            "initialize" => {
                let requested = request.params["protocolVersion"]
                    .as_str()
                    .unwrap_or_default();
                let version = PROTOCOL_VERSIONS
                    .iter()
                    .find(|v| **v == requested)
                    .unwrap_or(&PROTOCOL_VERSIONS[0]);
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": "zaribox",
                            "title": "ZariBox",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": INSTRUCTIONS,
                    }),
                )
            }
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({ "tools": tool_descriptors() })),
            "tools/call" => match self.tool_result(request.params) {
                Ok(result) => rpc_result(id, result),
                Err((code, message)) => rpc_error(id, code, message),
            },
            other => rpc_error(id, -32601, format!("method not found: {other}")),
        };
        Some(response)
    }

    /// Serve requests from stdin until EOF.
    pub fn serve(&self) -> Result<()> {
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout().lock();
        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(response) = self.handle(&line) {
                writeln!(stdout, "{response}")?;
                stdout.flush()?;
            }
        }
        Ok(())
    }
}

pub fn main() -> ExitCode {
    let result = Tools::new(Service::default(), None, None).and_then(|tools| tools.serve());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zaribox-mcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{Sandbox, service};

    const AGENT: &str = "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nRuntime:\n  Image: alpine\n";

    fn tools(sandbox: &Sandbox) -> Tools {
        let (service, _) = service();
        Tools::new(
            service,
            Some(sandbox.dir.path().to_path_buf()),
            Some(Duration::from_secs(60)),
        )
        .unwrap()
    }

    fn call(tools: &Tools, name: &str, args: Value) -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                           "params": { "name": name, "arguments": args } });
        tools.handle(&line.to_string()).unwrap()
    }

    fn error_text(response: &Value) -> String {
        assert_eq!(response["result"]["isError"], true, "{response}");
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn protocol_basics() {
        let sandbox = Sandbox::new();
        let tools = tools(&sandbox);
        let init = tools
            .handle(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(
            tools
                .handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        let list = tools
            .handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 8);
        assert_eq!(
            tools.handle(r#"{"id":3,"method":"nope"}"#).unwrap()["error"]["code"],
            -32601
        );
        assert_eq!(tools.handle("{").unwrap()["error"]["code"], -32700);
        assert_eq!(
            call(&tools, "zaribox_shell", json!({}))["error"]["code"],
            -32602
        );
    }

    #[test]
    fn agent_lifecycle() {
        let sandbox = Sandbox::new();
        sandbox.manifest("agent.yaml", AGENT);
        let tools = tools(&sandbox);
        let validated = call(
            &tools,
            "zaribox_validate",
            json!({ "manifest": "agent.yaml" }),
        );
        assert_eq!(
            validated["result"]["structuredContent"]["security_profile"],
            "agent"
        );
        let created = call(
            &tools,
            "zaribox_create",
            json!({ "manifest": "agent.yaml" }),
        );
        assert_eq!(
            created["result"]["structuredContent"]["actions"][0],
            "create"
        );
        let exec = call(
            &tools,
            "zaribox_exec",
            json!({ "target": "agent", "argv": ["id"] }),
        );
        assert_eq!(exec["result"]["isError"], false, "{exec}");
        assert_eq!(exec["result"]["structuredContent"]["exit_code"], 0);
        let list = call(&tools, "zaribox_list", json!({}));
        assert_eq!(
            list["result"]["structuredContent"]["result"][0]["name"],
            "agent"
        );
        let refused = call(&tools, "zaribox_remove", json!({ "target": "agent" }));
        assert!(error_text(&refused).contains("confirm=true"));
        let removed = call(
            &tools,
            "zaribox_remove",
            json!({ "target": "agent", "confirm": true }),
        );
        assert_eq!(removed["result"]["structuredContent"]["changed"], true);
    }

    #[test]
    fn rejects_unsafe_requests() {
        let sandbox = Sandbox::new();
        sandbox.manifest("desk.yaml", "Image: archlinux\n");
        sandbox.manifest("agent.yaml", AGENT);
        let tools = tools(&sandbox);
        for (name, args, needle) in [
            (
                "zaribox_validate",
                json!({ "manifest": "desk.yaml" }),
                "versioned AgentBox",
            ),
            (
                "zaribox_validate",
                json!({ "manifest": "../x.yaml" }),
                "outside the MCP project root",
            ),
            (
                "zaribox_validate",
                json!({ "manifest": "/etc/passwd" }),
                "outside the MCP project root",
            ),
            (
                "zaribox_validate",
                json!({ "manifest": "agent.yaml", "extra": 1 }),
                "invalid tool arguments",
            ),
            (
                "zaribox_exec",
                json!({ "target": "agent", "argv": [] }),
                "at least one",
            ),
            (
                "zaribox_exec",
                json!({ "target": "agent", "argv": ["id"], "timeout": 61 }),
                "timeout must be",
            ),
            (
                "zaribox_exec",
                json!({ "target": "agent", "argv": ["id"], "timeout": -1 }),
                "timeout must be",
            ),
        ] {
            let text = error_text(&call(&tools, name, args.clone()));
            assert!(text.contains(needle), "{name} {args}: {text}");
        }
    }

    #[test]
    fn cleanup_expired_agentboxes() {
        let sandbox = Sandbox::new();
        sandbox.manifest(
            "agent.yaml",
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n",
        );
        let tools = tools(&sandbox);
        let created = call(
            &tools,
            "zaribox_create",
            json!({ "manifest": "agent.yaml" }),
        );
        assert_eq!(created["result"]["isError"], false, "{created}");

        let cleaned = call(&tools, "zaribox_cleanup", json!({}));
        assert_eq!(cleaned["result"]["isError"], false, "{cleaned}");
        assert_eq!(
            cleaned["result"]["structuredContent"]["removed"],
            json!(["agent"])
        );

        let again = call(&tools, "zaribox_cleanup", json!({}));
        assert_eq!(again["result"]["structuredContent"]["removed"], json!([]));
        let list = call(&tools, "zaribox_list", json!({}));
        assert_eq!(
            list["result"]["structuredContent"]["result"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn cleanup_reports_partial_removal_failure() {
        let sandbox = Sandbox::new();
        let (service, fake) = service();
        let tools = Tools::new(service, Some(sandbox.dir.path().to_path_buf()), None).unwrap();
        for name in ["blocked", "removed"] {
            let file = format!("{name}.yaml");
            sandbox.manifest(&file, "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  TTL: 0\nRuntime:\n  Image: alpine\n");
            let response = call(&tools, "zaribox_create", json!({ "manifest": file }));
            assert_eq!(response["result"]["isError"], false);
        }
        fake.borrow_mut().fail_remove = Some("id-1".into());
        let response = call(&tools, "zaribox_cleanup", json!({}));
        let text = error_text(&response);
        assert!(
            text.contains("blocked") && text.contains("remove failed"),
            "{text}"
        );
        assert_eq!(
            response["result"]["structuredContent"]["removed"],
            json!(["removed"])
        );
        assert!(fake.borrow().containers.contains_key("blocked"));
        assert_eq!(tools.service.list().unwrap()[0].name, "blocked");
    }

    #[test]
    fn scoped_operations_require_the_live_agent_profile() {
        use crate::config::Profile;
        use crate::engine::LABEL_PROFILE;
        let sandbox = Sandbox::new();
        sandbox.manifest("agent.yaml", &format!("{AGENT}Metadata:\n  TTL: 0\n"));
        let (service, fake) = service();
        let tools = Tools::new(service, Some(sandbox.dir.path().to_path_buf()), None).unwrap();
        let created = call(
            &tools,
            "zaribox_create",
            json!({ "manifest": "agent.yaml" }),
        );
        assert_eq!(created["result"]["isError"], false);
        let mut state = fake.borrow_mut();
        state
            .containers
            .get_mut("agent")
            .unwrap()
            .insert(LABEL_PROFILE.into(), Profile::Default.as_str().into());
        state.calls.clear();
        drop(state);
        for (tool, args) in [
            ("zaribox_status", json!({ "target": "agent" })),
            ("zaribox_plan", json!({ "manifest": "agent.yaml" })),
            (
                "zaribox_create",
                json!({ "manifest": "agent.yaml", "allow_destructive": true }),
            ),
            (
                "zaribox_exec",
                json!({ "target": "agent", "argv": ["true"] }),
            ),
            (
                "zaribox_remove",
                json!({ "target": "agent", "confirm": true }),
            ),
        ] {
            let response = call(&tools, tool, args);
            assert!(
                error_text(&response).contains("profile"),
                "{tool}: {response}"
            );
        }
        let list = call(&tools, "zaribox_list", json!({}));
        assert_eq!(list["result"]["structuredContent"]["result"], json!([]));
        let cleanup = call(&tools, "zaribox_cleanup", json!({}));
        assert!(error_text(&cleanup).contains("profile"));
        assert_eq!(cleanup["result"]["structuredContent"]["removed"], json!([]));
        assert!(fake.borrow().calls.is_empty());
    }

    #[test]
    fn manifest_argument_requires_the_exact_file() {
        let sandbox = Sandbox::new();
        sandbox.manifest("agent.yaml", AGENT);
        let tools = tools(&sandbox);
        for path in ["agent", "missing-directory/../agent.yaml"] {
            let response = call(&tools, "zaribox_validate", json!({ "manifest": path }));
            assert!(error_text(&response).contains("manifest not found"));
        }
    }

    #[test]
    fn manifest_paths_are_literal_and_resolve_in_root_symlinks() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest(
            "$HOME-agent.yaml",
            &format!("{AGENT}Metadata:\n  Name: sample\n"),
        );
        std::os::unix::fs::symlink(&path, sandbox.dir.path().join("alias.yaml")).unwrap();
        let tools = tools(&sandbox);
        for manifest in ["$HOME-agent.yaml", "alias.yaml"] {
            let reply = call(&tools, "zaribox_validate", json!({ "manifest": manifest }));
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(
                reply["result"]["structuredContent"]["config_path"],
                json!(path)
            );
        }
    }

    #[test]
    fn plan_and_status_expose_rebuild_and_drift_in_structured_content() {
        let sandbox = Sandbox::new();
        let path = sandbox.manifest("agent.yaml", AGENT);
        let tools = tools(&sandbox);
        let status = || {
            call(&tools, "zaribox_status", json!({ "target": "agent.yaml" }))["result"]
                ["structuredContent"].clone()
        };
        assert_eq!(status()["runtime_state"], "missing");
        let created = call(
            &tools,
            "zaribox_create",
            json!({ "manifest": "agent.yaml" }),
        );
        assert_eq!(created["result"]["isError"], false);
        std::fs::write(
            path,
            format!("{AGENT}Metadata:\n  Labels: {{ team: demo }}\n"),
        )
        .unwrap();
        let response = call(&tools, "zaribox_plan", json!({ "manifest": "agent.yaml" }));
        let plan = &response["result"]["structuredContent"];
        assert_eq!(plan["requires_force"], true);
        assert_eq!(plan["rebuild"]["changed_fields"], json!(["labels"]));
        assert_eq!(
            plan["rebuild"]["field_diff_scope"],
            "manifest_and_resolved_paths"
        );
        assert_eq!(plan["rebuild"]["preserves"]["home"], true);
        let status = status();
        assert_eq!(status["runtime_state"], "running");
        assert_eq!(status["config_state"], "drifted");
        assert_eq!(status["package_state"], "in_sync");
        assert!(status["desired_image"].is_string());
        assert_eq!(status["live_image_digest"], "sha256:feed");
    }

    #[test]
    fn name_lookup_uses_scoped_record_not_implicit_filename() {
        let sandbox = Sandbox::new();
        sandbox.manifest("agent.yaml", AGENT);
        let tools = tools(&sandbox);
        let response = call(&tools, "zaribox_status", json!({ "target": "agent" }));
        assert!(error_text(&response).contains("no AgentBox named 'agent'"));
        assert!(
            !call(
                &tools,
                "zaribox_create",
                json!({ "manifest": "agent.yaml" })
            )["result"]["isError"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            call(&tools, "zaribox_status", json!({ "target": "agent" }))["result"]["structuredContent"]
                ["exists"],
            true
        );
    }

    #[test]
    fn cleanup_rejects_unknown_args_and_stays_in_root() {
        let sandbox = Sandbox::new();
        let tools = tools(&sandbox);
        let text = error_text(&call(&tools, "zaribox_cleanup", json!({ "confirm": true })));
        assert!(text.contains("invalid tool arguments"), "{text}");

        // Expired AgentBox outside the MCP root must not be removed by zaribox_cleanup.
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join("foreign.yaml");
        std::fs::write(
            &foreign,
            "ApiVersion: zaribox.dev/v1\nKind: AgentBox\nMetadata:\n  Name: foreign\n  TTL: 0\nRuntime:\n  Image: alpine\n",
        )
        .unwrap();
        tools
            .service
            .ensure(
                Some(foreign.to_str().unwrap()),
                crate::service::EnsureOptions::default(),
            )
            .unwrap();
        let cleaned = call(&tools, "zaribox_cleanup", json!({}));
        assert_eq!(cleaned["result"]["structuredContent"]["removed"], json!([]));
        assert!(
            tools
                .service
                .list()
                .unwrap()
                .iter()
                .any(|b| b.name == "foreign")
        );
    }
}
