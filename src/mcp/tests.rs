use serde_json::json;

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
    json!({"result": tools.tool_result(name,args)})
}

fn error_text(response: &Value) -> String {
    assert_eq!(response["result"]["isError"], true, "{response}");
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn tool_queue_is_bounded() {
    let sandbox = Sandbox::new();
    let server = Server::new(tools(&sandbox).settings, false);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (_client, transport) = tokio::io::duplex(4096);
            let running = rmcp::service::serve_directly(server, transport, None);
            let _held = running.service().slot.clone().try_acquire_owned().unwrap();
            let mut pending = Vec::new();
            for id in 1..=9 {
                let ctx = RequestContext::new(
                    rmcp::model::NumberOrString::Number(id),
                    running.peer().clone(),
                );
                let mut call = Box::pin(
                    running
                        .service()
                        .call_tool(CallToolRequestParams::new("zaribox_list"), ctx),
                );
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                match call.as_mut().poll(&mut cx) {
                    std::task::Poll::Pending => pending.push(call),
                    std::task::Poll::Ready(Ok(CallToolResponse::Complete(result))) => {
                        assert_eq!(result.is_error, Some(true));
                        assert!(serde_json::to_string(&result).unwrap().contains("busy"));
                    }
                    _ => panic!("unexpected tool response"),
                }
            }
            assert_eq!(pending.len(), 8);
        });
}

#[test]
fn cancelled_waiting_call_never_starts() {
    let sandbox = Sandbox::new();
    sandbox.manifest("agent.yaml", AGENT);
    let settings = tools(&sandbox).settings;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let server = Server::new(settings, false);
            let (_client, transport) = tokio::io::duplex(4096);
            let running = rmcp::service::serve_directly(server, transport, None);
            let ctx = RequestContext::new(
                rmcp::model::NumberOrString::Number(1),
                running.peer().clone(),
            );
            let cancel = ctx.ct.clone();
            let held = running.service().slot.clone().try_acquire_owned().unwrap();
            let request = CallToolRequestParams::new("zaribox_validate").with_arguments(
                json!({"manifest":"agent.yaml"})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            tokio::spawn(async move {
                cancel.cancel();
                drop(held);
            });
            let result = running.service().call_tool(request, ctx).await.unwrap();
            let CallToolResponse::Complete(result) = result else {
                panic!("expected complete result")
            };
            let result = serde_json::to_value(result).unwrap();
            assert_eq!(result["isError"], true, "{result}");
            assert!(
                result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("cancelled")
            );
        });
}

#[test]
fn failed_command_is_a_structured_tool_error() {
    let sandbox = Sandbox::new();
    sandbox.manifest("agent.yaml", AGENT);
    let (service, fake) = service();
    let tools = Tools::new(service, Some(sandbox.dir.path().to_path_buf()), None).unwrap();
    tools
        .call("zaribox_create", json!({"manifest":"agent.yaml"}))
        .unwrap();
    fake.borrow_mut().fail_exec = true;
    let response = call(
        &tools,
        "zaribox_exec",
        json!({"target":"agent", "argv":["false"]}),
    );
    assert_eq!(response["result"]["structuredContent"]["exit_code"], 1);
    assert_eq!(response["result"]["isError"], true);
    let timeout = call(
        &tools,
        "zaribox_exec",
        json!({"target":"agent", "argv":["true"], "timeout": 1e-9}),
    );
    assert_eq!(
        timeout["result"]["structuredContent"]["timed_out"], true,
        "{timeout}"
    );
    assert_eq!(timeout["result"]["isError"], true);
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
