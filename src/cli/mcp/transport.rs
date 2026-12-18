//! One short-lived StudioMCP child per invocation. Do not retry timed-out
//! mutations. Dropping the transport always closes and reaps the child.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
	io::{BufRead, BufReader, IsTerminal, Write},
	process::{Child, Command, Stdio},
	sync::mpsc::{self, Receiver},
	time::{Duration, Instant},
};

pub(super) struct Session {
	child: Child,
	lines: Receiver<std::io::Result<String>>,
	id: u64,
}

impl Drop for Session {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

impl Session {
	pub fn connect() -> Result<Self> {
		let program = std::env::var_os("WSYNC_STUDIO_MCP").unwrap_or_else(|| {
			if cfg!(target_os = "macos") {
				"/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP".into()
			} else {
				"StudioMCP".into()
			}
		});
		let mut child = Command::new(program)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.context("Cannot launch Roblox StudioMCP. Set WSYNC_STUDIO_MCP to its executable path")?;
		let stdout = child.stdout.take().unwrap();
		let (tx, lines) = mpsc::sync_channel(8);
		std::thread::spawn(move || {
			for line in BufReader::new(stdout).lines() {
				if tx.send(line).is_err() {
					break;
				}
			}
		});
		let mut session = Self { child, lines, id: 0 };
		session.request(
			"initialize",
			json!({
				"protocolVersion":"2025-06-18", "capabilities":{"elicitation":{"form":{}}},
				"clientInfo":{"name":"wsync","version":env!("CARGO_PKG_VERSION")}
			}),
		)?;
		session.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
		Ok(session)
	}

	fn send(&mut self, message: Value) -> Result<()> {
		let input = self.child.stdin.as_mut().unwrap();
		writeln!(input, "{message}")?;
		Ok(input.flush()?)
	}

	fn request(&mut self, method: &str, params: Value) -> Result<Value> {
		self.id += 1;
		self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
		let deadline = Instant::now() + Duration::from_secs(330);
		loop {
			let line = self
				.lines
				.recv_timeout(deadline.saturating_duration_since(Instant::now()))
				.context("StudioMCP did not finish. Inspect Studio before retrying any write")??;
			let reply: Value = serde_json::from_str(&line)?;
			if let Some(method) = reply.get("method") {
				if let Some(id) = reply.get("id") {
					let response = if method == "elicitation/create" {
						json!({"result":prompt(&reply["params"])?})
					} else if method == "ping" {
						json!({"result":{}})
					} else {
						json!({"error":{"code":-32601,"message":"Unsupported client method"}})
					};
					let mut message = response;
					message["jsonrpc"] = json!("2.0");
					message["id"] = id.clone();
					self.send(message)?;
				}
				continue;
			}
			ensure!(reply["id"] == self.id, "Unexpected StudioMCP response ID");
			if let Some(err) = reply.get("error") {
				bail!("StudioMCP: {err}");
			}
			return reply.get("result").cloned().context("Missing StudioMCP result");
		}
	}

	pub fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
		let reply = self.request("tools/call", json!({"name":tool,"arguments":args}))?;
		let content = reply["content"].as_array().context("Missing MCP content")?;
		ensure!(reply["isError"] != true, "{tool} failed: {}", reply["content"]);
		if let Some(text) = content
			.first()
			.filter(|_| content.len() == 1)
			.and_then(|v| v["text"].as_str())
		{
			return Ok(serde_json::from_str(text).unwrap_or_else(|_| json!(text)));
		}
		Ok(reply["content"].clone())
	}
}

// The global --yes flag never approves an MCP prompt. Only accept boolean
// confirmation forms, with the exact question visible to a terminal user.
fn prompt(params: &Value) -> Result<Value> {
	ensure!(
		std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
		"Studio approval required. Use an interactive terminal or request_permission_change in your MCP client"
	);
	let question = params["message"].as_str().context("Missing approval message")?;
	let fields = params["requestedSchema"]["properties"]
		.as_object()
		.context("Unsupported MCP approval form")?;
	let mut content = json!({});
	eprintln!("Roblox Studio request: {question:?}");
	for (key, field) in fields {
		ensure!(
			field["type"] == "boolean",
			"Unsupported approval field. Use Studio MCP directly"
		);
		let title = field["title"].as_str().unwrap_or(key);
		let description = field["description"].as_str().unwrap_or_default();
		let value = dialoguer::Confirm::new()
			.with_prompt(format!("{title:?} {description:?}"))
			.default(false)
			.interact()?;
		content[key] = json!(value);
	}
	if !dialoguer::Confirm::new()
		.with_prompt("Approve this Roblox Studio request?")
		.default(false)
		.interact()?
	{
		return Ok(json!({"action":"decline"}));
	}
	Ok(json!({"action":"accept","content":content}))
}
