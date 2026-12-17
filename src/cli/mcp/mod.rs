//! Native Studio controls. StudioMCP owns authorization and the DataModel
//! boundary. WSync never silently substitutes a different place or model.
mod transport;
use self::transport::Session;
use crate::project::Project;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::{fs, io::Write, path::PathBuf};

/// Control a single Studio via Roblox's StudioMCP executable (JSON output)
#[derive(Parser)]
pub struct Mcp {
	/// Exact Studio instance ID from 'mcp studios'
	#[arg(long)]
	studio_id: Option<String>,
	/// Match a published place listed by this WSync project
	#[arg(long)]
	project: Option<PathBuf>,
	/// Narrow a multi-place project to one open place
	#[arg(long)]
	place_id: Option<u64>,
	/// Request missing permission keys before running the action (repeatable)
	#[arg(long, requires = "reason")]
	request: Vec<String>,
	/// Explain the permission request in Studio
	#[arg(long, requires = "request")]
	reason: Option<String>,
	#[command(subcommand)]
	action: Action,
}

#[derive(Clone, Copy, ValueEnum)]
enum Model {
	Edit,
	Server,
	Client,
}

impl Model {
	fn name(self) -> &'static str {
		match self {
			Self::Edit => "Edit",
			Self::Server => "Server",
			Self::Client => "Client",
		}
	}
}

#[derive(Subcommand)]
enum Action {
	/// List Studio instance IDs, place IDs and available DataModels
	Studios,
	/// Inspect the selected Studio
	State,
	/// From the Start Page, list recent places or places in a universe
	Places {
		#[arg(long)]
		universe: Option<u64>,
	},
	/// Open a cloud place or template by ID, or a local file
	Open {
		#[arg(long, required_unless_present = "file", conflicts_with = "file")]
		id: Option<u64>,
		#[arg(long, requires = "id")]
		universe: Option<u64>,
		#[arg(long)]
		file: Option<PathBuf>,
	},
	/// Return to the Start Page. Studio prompts for unsaved changes
	Close,
	/// Save the current place after play stops. Never publishes
	Save,
	/// Start an MCP playtest. Keep the Studio window unminimized
	Play,
	/// Stop the selected Studio playtest
	Stop,
	/// Run a Luau file. Edit persists, Server and Client are temporary
	Eval {
		#[arg(long)]
		model: Model,
		file: PathBuf,
	},
	/// Save a Studio screenshot without overwriting an existing file
	Capture {
		#[arg(long)]
		model: Model,
		output: PathBuf,
	},
	/// Debug installed WSync or rerun its current in-memory working copy
	Reload {
		/// Discard any unsaved WSync debug copy and load the installed plugin
		#[arg(long)]
		discard_working_copy: bool,
	},
	/// Read permissions, optionally requesting missing keys with --request
	Permissions,
}

fn select<'a>(
	studios: &'a Value,
	studio: Option<&str>,
	place: Option<u64>,
	project: Option<&Project>,
) -> Result<&'a Value> {
	ensure!(
		studio.is_some() || place.is_some() || project.is_some(),
		"Select --studio-id, --place-id or --project"
	);
	let mut matches = studios["studios"]
		.as_array()
		.context("Missing Studio list")?
		.iter()
		.filter(|row| {
			let id = row["placeId"].as_u64();
			studio.is_none_or(|s| row["id"] == s)
				&& place.is_none_or(|p| p != 0 && id == Some(p))
				&& project.is_none_or(|p| {
					p.game_id.is_none_or(|u| row["universeId"] == u)
						&& if p.place_ids.is_empty() {
							p.game_id.is_some() && (place.is_some() || studio.is_some())
						} else {
							id.is_some_and(|v| v != 0 && p.place_ids.contains(&v))
						}
				})
		});
	let target = matches
		.next()
		.context("No matching Studio. Run wsync mcp studios and check the project IDs")?;
	ensure!(
		matches.next().is_none(),
		"Multiple matching Studios. Specify --studio-id"
	);
	Ok(target)
}

fn missing(perms: &Value, keys: &[String]) -> Result<Vec<Value>> {
	let entries = perms["experience"]["permissions"]
		.as_array()
		.context("No experience permissions returned")?;
	let mut changes = vec![];
	for key in keys {
		let item = entries
			.iter()
			.find(|p| p["key"] == *key)
			.with_context(|| format!("Unknown permission: {key}"))?;
		if item["allowed"] != true && item["always_allowed"] != true {
			changes.push(json!({"permission": key, "allowed": true}));
		}
	}
	Ok(changes)
}

fn save_capture(reply: &Value, output: PathBuf) -> Result<Value> {
	let img = reply
		.as_array()
		.and_then(|items| items.iter().find(|v| v["type"] == "image"))
		.context("Studio did not return an image")?;
	let extension = output
		.extension()
		.and_then(|ext| ext.to_str())
		.unwrap_or_default()
		.to_lowercase();
	match img["mimeType"].as_str() {
		Some("image/jpeg") => ensure!(
			matches!(extension.as_str(), "jpg" | "jpeg"),
			"Studio returned JPEG. Use a .jpg destination"
		),
		Some("image/png") => ensure!(extension == "png", "Studio returned PNG. Use a .png destination"),
		_ => anyhow::bail!("Unknown screenshot format"),
	}
	let bytes = STANDARD.decode(img["data"].as_str().context("Missing image bytes")?)?;
	let mut file = fs::File::create_new(&output)?;
	file.write_all(&bytes)?;
	Ok(json!({"path":output,"bytes":bytes.len(),"mimeType":img["mimeType"]}))
}

impl Mcp {
	pub fn main(self) -> Result<()> {
		let mut session = Session::connect()?;
		let studios = session.call("list_roblox_studios", json!({}))?;
		if matches!(self.action, Action::Studios) {
			ensure!(self.request.is_empty(), "Use permissions to request access");
			println!("{studios}");
			return Ok(());
		}
		let project = self
			.project
			.map(|p| Project::load(&if p.is_dir() { p.join("default.project.json") } else { p }))
			.transpose()?;
		let target = select(&studios, self.studio_id.as_deref(), self.place_id, project.as_ref())?;
		let studio = target["id"].as_str().context("Missing Studio ID")?;
		let args = json!({"studio_id":studio});
		let mut keys = self.request;
		let (tool, mut params) = match &self.action {
			Action::Studios => unreachable!(),
			Action::State => ("get_studio_state", json!({})),
			Action::Places { universe } => (
				"list_place",
				match universe {
					Some(u) => json!({"source":"universe_places","universe_id":u}),
					None => json!({"source":"recent"}),
				},
			),
			Action::Open { id, universe, file } => {
				ensure!(
					self.studio_id.is_some() && project.is_none() && self.place_id.is_none(),
					"Open requires --studio-id alone for the destination window"
				);
				let mut p = match file {
					Some(f) => json!({"file_path":fs::canonicalize(f)?}),
					None => json!({"place_id":id}),
				};
				if let Some(u) = universe {
					p["universe_id"] = json!(u);
				}
				("open_place", p)
			}
			Action::Close => {
				ensure!(target["mode"] == "Edit", "Stop play before closing");
				("close_place", json!({}))
			}
			Action::Save => {
				ensure!(target["mode"] == "Edit", "Stop play before saving");
				if target["persistedToCloud"] == true {
					keys.push("open-cloud:universe:write".into());
				}
				("save_place", json!({}))
			}
			Action::Play | Action::Stop => {
				let start = matches!(self.action, Action::Play);
				ensure!(
					target["mode"] == if start { "Edit" } else { "Play" },
					"Check Studio mode before starting or stopping play"
				);
				("start_stop_play", json!({"is_start":start}))
			}
			Action::Eval { model, file } => (
				"execute_luau",
				json!({"datamodel_type":model.name(),"code":fs::read_to_string(file)?}),
			),
			Action::Capture { model, output } => {
				ensure!(!matches!(model, Model::Server), "Capture requires edit or client");
				ensure!(!output.exists(), "Capture output already exists");
				(
					"screen_capture",
					json!({"datamodel_type":model.name(),"capture_id":format!("wsync_{}",std::process::id())}),
				)
			}
			Action::Reload { discard_working_copy } => {
				ensure!(target["mode"] == "Edit", "Stop play before reloading WSync");
				keys.push("feature-permission:studio.plugin:apis".into());
				(
					"execute_luau",
					json!({"datamodel_type":"Edit","code":format!("local discard = {discard_working_copy}\n{}",include_str!("reload.luau"))}),
				)
			}
			Action::Permissions => ("get_permissions", json!({})),
		};
		if !keys.is_empty() {
			keys.sort();
			keys.dedup();
			let perms = session.call("get_permissions", args.clone())?;
			let changes = missing(&perms, &keys)?;
			if !changes.is_empty() {
				ensure!(
					perms["requests_enabled"] == true,
					"Permission requests are disabled in Studio"
				);
				let reason = self
					.reason
					.as_deref()
					.unwrap_or(if matches!(self.action, Action::Save) {
						"Save a new version of the open Roblox place without publishing."
					} else {
						"Reload the local WSync plugin and check Studio Output."
					});
				session.call(
					"request_permission_change",
					json!({"studio_id":studio,"changes":changes,"reason":reason}),
				)?;
				let updated = session.call("get_permissions", args.clone())?;
				ensure!(
					missing(&updated, &keys)?.is_empty(),
					"Permission not granted. Action cancelled"
				);
				let latest = session.call("list_roblox_studios", json!({}))?;
				let current = select(&latest, Some(studio), self.place_id, project.as_ref())?;
				for key in ["placeId", "universeId", "file", "mode"] {
					ensure!(
						current[key] == target[key],
						"Studio changed during approval. Action cancelled"
					);
				}
			}
		}
		params["studio_id"] = json!(studio);
		let mut reply = session.call(tool, params)?;
		if let Action::Capture { output, .. } = self.action {
			reply = save_capture(&reply, output)?;
		}
		println!("{reply}");
		Ok(())
	}
}
