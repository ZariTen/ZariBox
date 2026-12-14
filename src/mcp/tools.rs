//! Tool schemas, project-scoped manifest access, and typed dispatch.

use super::*;
use crate::config::{self, Manifest, StringMap};
use crate::process::Deadline;
use crate::service::{self, Access, DEFAULT_LOCK_TIMEOUT, EnsureOptions, ExecRequest};
use crate::state;
use anyhow::bail;
use rmcp::handler::server::common::{schema_for_input, schema_for_output};
use rmcp::model::{JsonObject, ToolAnnotations};
use schemars::JsonSchema;
use schemars::transform::{RestrictFormats, Transform};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const OUTPUT_LIMIT: usize = 1024 * 1024;
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ManifestArgs {
    /// Exact YAML file path relative to the project root, including its extension.
    #[schemars(length(min = 1))]
    manifest: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    /// Exact YAML file path relative to the project root, including its extension.
    #[schemars(length(min = 1))]
    manifest: String,
    #[serde(default)]
    /// Only enable after reviewing requires_force and obtaining user approval.
    allow_destructive: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TargetArgs {
    /// Managed AgentBox name or exact manifest path inside the project root.
    #[schemars(length(min = 1))]
    target: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ExecArgs {
    /// Managed AgentBox name or exact manifest path inside the project root.
    #[schemars(length(min = 1))]
    target: String,
    /// Executable followed by separate arguments, e.g. ["python", "--version"].
    #[schemars(length(min = 1))]
    argv: Vec<String>,
    /// Total seconds for locks, startup and execution.
    timeout: Option<f64>,
    /// Working directory inside the container.
    workdir: Option<String>,
    #[serde(default)]
    env: StringMap,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveArgs {
    /// Managed AgentBox name or exact manifest path inside the project root.
    #[schemars(length(min = 1))]
    target: String,
    /// Set only after the user approves removal.
    #[schemars(!default, extend("const" = true))]
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("properties" = {}))]
struct NoArgs {}

#[derive(Serialize, JsonSchema)]
struct ListResult {
    result: Vec<service::BoxSummary>,
}

// Keep the SDK's separate deserialize/serialize contracts, but only advertise
// formats defined by the schema dialect. Strict clients may reject `uint` etc.
fn portable_schema(raw: Arc<JsonObject>) -> Arc<JsonObject> {
    let mut schema = schemars::Schema::from(Arc::unwrap_or_clone(raw));
    RestrictFormats::default().transform(&mut schema);
    Arc::new(std::mem::take(schema.ensure_object()))
}

fn descriptor<I: JsonSchema + 'static, O: JsonSchema + 'static>(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    hints: ToolAnnotations,
) -> Tool {
    let input = schema_for_input::<I>().expect("tool arguments must be objects");
    Tool::new(name, description, portable_schema(input))
        .with_title(title)
        .with_annotations(hints)
        .with_raw_output_schema(portable_schema(schema_for_output::<O>()))
}

pub(super) fn tool_descriptors(max_timeout: Duration, read_only: bool) -> Vec<Tool> {
    let read = ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .idempotent(true)
        .open_world(false);
    let remove = ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .idempotent(true)
        .open_world(false);
    let execute = remove.clone().open_world(true).idempotent(false);
    let mut exec = descriptor::<ExecArgs, service::ExecResult>(
        "zaribox_exec",
        "Execute Command in AgentBox",
        "Run one non-interactive command as the AgentBox user. No implicit shell. May modify writable mounts. Check exit_code, timed_out and truncated; combined output is capped at 1 MiB.",
        execute.clone(),
    );
    let schema = Arc::make_mut(&mut exec.input_schema);
    let timeout = &mut schema["properties"]["timeout"];
    timeout["exclusiveMinimum"] = json!(0);
    timeout["maximum"] = json!(max_timeout.as_secs_f64());
    timeout["default"] = json!(DEFAULT_EXEC_TIMEOUT.min(max_timeout).as_secs_f64());
    let mut tools = vec![
        descriptor::<ManifestArgs, service::Validation>(
            "zaribox_validate",
            "Validate AgentBox Manifest",
            "Check an AgentBox YAML file and its host policy without creating a box. Returns the resolved path, name, image and profile.",
            read.clone(),
        ),
        descriptor::<ManifestArgs, service::Plan>(
            "zaribox_plan",
            "Plan AgentBox Changes",
            "Preview creation or reconciliation without applying it. Check actions, requires_force and rebuild before zaribox_create.",
            read.clone(),
        ),
        descriptor::<CreateArgs, service::Operation>(
            "zaribox_create",
            "Create or Update AgentBox",
            "Apply a reviewed manifest. May pull images, install packages or run setup commands. Rebuilding replaces the writable layer but preserves the dedicated home.",
            execute,
        ),
        descriptor::<TargetArgs, service::Status>(
            "zaribox_status",
            "Inspect AgentBox Status",
            "Check runtime state, configuration drift, packages and expiry. For an uncreated box, pass its manifest path instead of a name.",
            read.clone(),
        ),
        exec,
        descriptor::<RemoveArgs, service::Operation>(
            "zaribox_remove",
            "Remove AgentBox",
            "Remove one managed AgentBox and its writable layer. Preserves its dedicated home. Requires confirm=true.",
            remove.clone(),
        ),
        descriptor::<NoArgs, ListResult>(
            "zaribox_list",
            "List Project AgentBoxes",
            "Find managed AgentBoxes under the project root. Returns names, paths, runtime state, images and expiry in result.",
            read,
        ),
        descriptor::<NoArgs, service::CleanupReport>(
            "zaribox_cleanup",
            "Cleanup Expired AgentBoxes",
            "Remove expired project AgentBoxes and stale operation leases. Preserves dedicated homes. Check removed and any partial errors.",
            remove,
        ),
    ];
    // This is an allowlist, not authorization based on advisory MCP hints.
    if read_only {
        tools.retain(|tool| {
            matches!(
                tool.name.as_ref(),
                "zaribox_validate" | "zaribox_plan" | "zaribox_status" | "zaribox_list"
            )
        });
    }
    tools
}

fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T> {
    let args = if args.is_null() { json!({}) } else { args };
    serde_json::from_value(args).context("invalid tool arguments")
}

impl Tools {
    pub fn new(
        service: Service,
        root: Option<PathBuf>,
        max_timeout: Option<Duration>,
    ) -> Result<Self> {
        Ok(Self {
            service,
            settings: Settings::load(root, max_timeout)?,
        })
    }

    /// Resolve an existing literal path relative to the configured root.
    fn manifest_path(&self, path: &Path) -> Result<PathBuf> {
        let joined = self.settings.root.join(path);
        let canonical = std::fs::canonicalize(&joined);
        let resolved = canonical
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| paths::canonical(&joined));
        ensure!(
            resolved.starts_with(&self.settings.root),
            "path is outside the MCP project root '{}': {}",
            self.settings.root.display(),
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
            || self.settings.root.join(direct).symlink_metadata().is_ok()
        {
            return self.load_agent_file(&self.manifest_path(direct)?);
        }
        let mut matches = state::all_records()
            .into_iter()
            .filter(|record| {
                record.container_name == target
                    && Service::agent_record_in(record, &self.settings.root)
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
        self.dispatch(name, args).map(|(value, _)| value)
    }

    fn dispatch(&self, name: &str, args: Value) -> Result<(Value, bool)> {
        let mut failed = false;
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
                    None => Some(DEFAULT_EXEC_TIMEOUT.min(self.settings.max_timeout)),
                };
                let timeout = timeout
                    .filter(|t| !t.is_zero() && *t <= self.settings.max_timeout)
                    .with_context(|| {
                        format!(
                            "timeout must be between 0 and {} seconds",
                            self.settings.max_timeout.as_secs_f64()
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
                let result = self.service.exec_loaded(&config, request, deadline)?;
                failed = result.timed_out || result.exit_code != 0;
                serde_json::to_value(result)?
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
                let boxes = self.service.list_agents_in(&self.settings.root)?;
                serde_json::to_value(ListResult { result: boxes })?
            }
            "zaribox_cleanup" => {
                let _: NoArgs = parse_args(args)?;
                let report = self.service.cleanup_in(&self.settings.root);
                failed = !report.errors.is_empty();
                serde_json::to_value(report)?
            }
            other => bail!("unknown tool: {other}"),
        };
        Ok((value, failed))
    }

    pub(super) fn tool_result(&self, name: &str, args: Value) -> CallToolResult {
        match self.dispatch(name, args) {
            Ok((value, true)) => CallToolResult::structured_error(value),
            Ok((value, false)) => CallToolResult::structured(value),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))]),
        }
    }
}
