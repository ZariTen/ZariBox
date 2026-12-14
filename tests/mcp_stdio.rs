//! Exercise the actual executable over newline-delimited JSON, without Podman.
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::{Value, json};

struct Client {
    child: Child,
    output: Receiver<String>,
}

impl Client {
    fn start() -> Self {
        Self::with_read_only("false")
    }

    fn with_read_only(value: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zaribox-mcp"))
            .env("ZARIBOX_MCP_ROOT", env!("CARGO_MANIFEST_DIR"))
            .env("ZARIBOX_MCP_MAX_TIMEOUT", "60")
            .env("ZARIBOX_MCP_READ_ONLY", value)
            .env_remove("ZARIBOX_ALLOWED_MOUNT_ROOTS")
            .stderr(Stdio::piped())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, output }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    }

    fn request(&mut self, id: i32, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        let line = self
            .output
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("no reply to {method} ({id}): {e}"));
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id, "{response}");
        response
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.child.stdin.take();
        if std::thread::panicking() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn modern() -> Value {
    json!({"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    }})
}

#[test]
fn modern_discovery_and_inline_requests() {
    let mut client = Client::start();
    let discovery = client.request(1, "server/discover", modern());
    let result = &discovery["result"];
    assert_eq!(result["resultType"], "complete", "{discovery}");
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "zaribox"
    );
    assert!(result["capabilities"]["tools"].is_object());
    assert!(
        result["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!("2026-07-28"))
    );
    let mut unsupported = modern();
    unsupported["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let reply = client.request(2, "tools/list", unsupported);
    assert_eq!(reply["error"]["code"], -32022, "{reply}");
    let reply = client.request(3, "tools/list", modern());
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 8);
    let mut invalid_page = modern();
    invalid_page["cursor"] = json!("unknown");
    let reply = client.request(5, "tools/list", invalid_page);
    assert_eq!(reply["error"]["code"], -32602);
    let mut params = modern();
    params["name"] = json!("zaribox_shell");
    let reply = client.request(4, "tools/call", params);
    assert_eq!(reply["error"]["code"], -32602);
}

#[test]
fn malformed_frame_does_not_disrupt_the_next_request() {
    let mut client = Client::start();
    client.request(1, "server/discover", modern());
    // The official SDK ignores unparseable JSON instead of emitting an
    // uncorrelated error. A subsequent valid frame must still be delivered.
    client
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\n")
        .unwrap();
    let reply = client.request(2, "tools/list", modern());
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 8);
}

#[test]
fn legacy_clients_can_initialize_and_list_tools() {
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let mut client = Client::start();
        let init = client.request(
            0,
            "initialize",
            json!({
                "protocolVersion": version, "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], version);
        client.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        let reply = client.request(1, "tools/list", json!({}));
        assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 8);
        assert!(reply["result"].get("resultType").is_none());
        let reply = client.request(2, "nope", json!({}));
        assert_eq!(reply["error"]["code"], -32601);
    }
}

#[test]
fn tool_schemas_describe_inputs_and_structured_results() {
    let mut client = Client::start();
    let reply = client.request(1, "tools/list", modern());
    let tools = reply["result"]["tools"].as_array().unwrap();
    for tool in tools {
        let output = &tool["outputSchema"];
        assert_eq!(output["type"], "object", "{tool}");
        assert!(output["required"].is_array(), "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert!(tool["annotations"]["readOnlyHint"].is_boolean());
        // Strict JSON Schema clients reject Rust/OpenAPI numeric formats.
        for schema in [&tool["inputSchema"], output] {
            for format in ["uint", "int32", "double"] {
                assert!(
                    !schema
                        .to_string()
                        .contains(&format!(r#""format":"{format}""#)),
                    "{}: {format}",
                    tool["name"]
                );
            }
        }
    }
    let schema = |name| &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    let timeout = &schema("zaribox_exec")["properties"]["timeout"];
    assert_eq!(timeout["default"], 60.0);
    assert_eq!(timeout["maximum"], 60.0);
    assert_eq!(timeout["exclusiveMinimum"], 0);
    let remove = schema("zaribox_remove");
    assert_eq!(remove["properties"]["confirm"]["const"], true);
    assert!(remove["properties"]["confirm"].get("default").is_none());
    assert!(
        remove["required"]
            .as_array()
            .unwrap()
            .contains(&json!("confirm"))
    );
    assert_eq!(schema("zaribox_list")["properties"], json!({}));
    let mut params = modern();
    params["name"] = json!("zaribox_validate");
    params["arguments"] = json!({"manifest":"examples/agentbox.yaml"});
    let reply = client.request(2, "tools/call", params);
    let result = &reply["result"];
    assert_eq!(result["structuredContent"]["valid"], true, "{reply}");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, result["structuredContent"]);
}

#[test]
fn read_only_policy_restricts_both_listing_and_direct_calls() {
    let mut client = Client::with_read_only("true");
    let reply = client.request(1, "tools/list", modern());
    let names: Vec<_> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "zaribox_validate",
            "zaribox_plan",
            "zaribox_status",
            "zaribox_list"
        ]
    );
    for (id, name) in (2..).zip([
        "zaribox_create",
        "zaribox_exec",
        "zaribox_remove",
        "zaribox_cleanup",
    ]) {
        let mut params = modern();
        params["name"] = json!(name);
        let reply = client.request(id, "tools/call", params);
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
}

#[test]
fn invalid_read_only_setting_stops_startup() {
    let mut client = Client::with_read_only("maybe");
    client.send(json!({"jsonrpc":"2.0", "id":1, "method":"server/discover", "params": modern()}));
    client.child.stdin.take();
    assert_eq!(
        client.output.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    let mut error = String::new();
    std::io::Read::read_to_string(client.child.stderr.as_mut().unwrap(), &mut error).unwrap();
    assert!(!client.child.wait().unwrap().success());
    assert!(error.contains("--read-only"), "{error}");
}

#[test]
fn help_and_version_work_without_a_client() {
    for flag in ["--help", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_zaribox-mcp"))
            .arg(flag)
            .env_remove("ZARIBOX_MCP_READ_ONLY")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("zaribox-mcp")
        );
    }
}
