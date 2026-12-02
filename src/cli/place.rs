//! `place` — the places of a multi-place game (place.json; Design §4.5).
//!
//! Every place is one project file in the same folder: `default.project.json`
//! for the main place, `<name>.project.json` for each additional one, served
//! by its own daemon. The code roots of all of them point at the same files,
//! which is the whole mechanism: a fix on disk is every place's fix, and a fix
//! made in one place's Studio reaches the others through disk.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Map, Value};
use std::{
	collections::HashSet,
	fs,
	path::{Path, PathBuf},
};

use super::client::{self, print_json, Client, Target, Targeting};
use crate::{
	config::Config,
	constants::PLACES_DIR,
	core::Core,
	ext::PathExt,
	project::{self, Project},
	server::sync_base,
	util::serialize_json,
	wsync_info,
};

const PROJECT_SUFFIX: &str = ".project.json";

/// Roots that hold a place's own map rather than the game's code
const DEFAULT_OWN_ROOTS: [&str; 2] = ["Workspace", "Lighting"];

/// How many outdated scripts `list` names before it only counts them
const LISTED_PATHS: usize = 5;

/// List or add the places of a multi-place game that share one code folder
#[derive(Parser)]
pub struct Place {
	#[command(subcommand)]
	command: Option<PlaceCommand>,

	/// Project path (defaults to the current directory)
	#[arg(long, value_name = "PATH", global = true)]
	project: Option<PathBuf>,

	/// Print the result as one JSON line
	#[arg(long, alias = "json", global = true)]
	raw: bool,
}

#[derive(Subcommand)]
enum PlaceCommand {
	/// Show every place, whether it is connected, and what it has not received yet
	List,
	/// Give another place of this game its own project file, sharing the code
	Add(Add),
}

#[derive(Parser)]
struct Add {
	/// Roblox place id
	#[arg(value_name = "PLACE_ID", value_parser = clap::value_parser!(u64).range(1..))]
	place_id: u64,

	/// Short name of the place, used for its project file and folder
	#[arg(long, value_name = "NAME")]
	name: String,

	/// Root this place keeps to itself instead of sharing (repeatable or
	/// comma-separated; replaces the default of Workspace and Lighting)
	#[arg(long, value_name = "ROOT", value_delimiter = ',')]
	own: Vec<String>,
}

impl Place {
	pub fn main(self) -> Result<()> {
		let main_path = main_project(self.project)?;

		Config::load_workspace(main_path.get_parent());

		match self.command.unwrap_or(PlaceCommand::List) {
			PlaceCommand::List => list(&main_path, self.raw),
			PlaceCommand::Add(add) => add.main(&main_path, self.raw),
		}
	}
}

/// The main place's project file, also when `--project` names another place's
fn main_project(project: Option<PathBuf>) -> Result<PathBuf> {
	let path = project::resolve(project.unwrap_or_default())?;

	if !path.exists() {
		bail!("No project file at {}", path.to_string());
	}

	if !Project::load(&path)?.is_additional_place() {
		return Ok(path);
	}

	place_files(path.get_parent())?
		.into_iter()
		.find(|(_, project)| !project.is_additional_place())
		.map(|(path, _)| path)
		.with_context(|| format!("{} has no main project file beside it", path.to_string()))
}

/// Every loadable place project in a folder, main places first
fn place_files(dir: &Path) -> Result<Vec<(PathBuf, Project)>> {
	let mut places: Vec<(PathBuf, Project)> = fs::read_dir(dir)?
		.filter_map(|entry| Some(entry.ok()?.path()))
		.filter(|path| path.is_file() && path.get_name().ends_with(PROJECT_SUFFIX))
		.filter_map(|path| Project::load(&path).ok().map(|project| (path, project)))
		.filter(|(_, project)| project.is_place())
		.collect();

	places.sort_by(|(a, left), (b, right)| {
		left.is_additional_place()
			.cmp(&right.is_additional_place())
			.then_with(|| a.cmp(b))
	});

	Ok(places)
}

impl Add {
	fn main(self, main_path: &Path, raw: bool) -> Result<()> {
		let dir = main_path.get_parent();
		let main = Project::load(main_path)?;

		if !main.is_place() {
			bail!("{} is not a place project", main_path.to_string());
		}

		// Without its own id the main project would also accept this place
		if main.place_ids.is_empty() {
			bail!(
				"{} does not say which place it belongs to. Add its id to \"placeIds\" first",
				main_path.to_string()
			);
		}

		let valid_name = !self.name.is_empty()
			&& self.name != "default"
			&& self
				.name
				.bytes()
				.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_');

		if !valid_name {
			bail!("--name must be lowercase letters, digits, `-` or `_`, and not `default`");
		}

		if let Some((path, _)) = place_files(dir)?
			.iter()
			.find(|(_, project)| project.place_ids.contains(&self.place_id))
		{
			bail!("Place {} is already served by {}", self.place_id, path.get_name());
		}

		let file = dir.join(format!("{}{PROJECT_SUFFIX}", self.name));

		if file.exists() {
			bail!("{} already exists", file.to_string());
		}

		let mapped: Vec<String> = main.node.tree.keys().cloned().collect();

		if let Some(unknown) = self.own.iter().find(|root| !mapped.contains(root)) {
			bail!(
				"{unknown} is not a root of this project (it maps {})",
				mapped.join(", ")
			);
		}

		let is_own = |root: &String| {
			if self.own.is_empty() {
				DEFAULT_OWN_ROOTS.contains(&root.as_str())
			} else {
				self.own.contains(root)
			}
		};

		let (own, shared): (Vec<String>, Vec<String>) = mapped.into_iter().partition(is_own);

		if shared.is_empty() {
			bail!("Nothing would be shared with the main place");
		}

		let mut document: Map<String, Value> = serde_json::from_str(&fs::read_to_string(main_path)?)?;

		// A fixed address belongs to one daemon
		for key in ["host", "serveAddress", "port", "servePort", "servePlaceIds"] {
			document.remove(key);
		}

		document.insert("name".into(), json!(format!("{} - {}", main.name, self.name)));
		document.insert("placeIds".into(), json!([self.place_id]));
		document.insert("sharedRoots".into(), json!(shared));

		let tree = document
			.get_mut("tree")
			.and_then(Value::as_object_mut)
			.context("The project has no tree")?;

		for root in &own {
			let path = format!("{PLACES_DIR}/{}/{root}", self.name);

			fs::create_dir_all(dir.join(&path))?;
			tree.insert(root.clone(), json!({ "$path": path }));
		}

		fs::write(&file, serialize_json(&document)?)?;

		if raw {
			print_json(&json!({
				"ok": true,
				"name": self.name,
				"placeId": self.place_id,
				"projectFile": file.to_string(),
				"sharedRoots": shared,
				"ownRoots": own,
			}));

			return Ok(());
		}

		wsync_info!("Created {} for place {}", file.to_string(), self.place_id);
		println!("Shared with the main place: {}", shared.join(", "));

		if !own.is_empty() {
			println!("Its own, in {PLACES_DIR}/{}: {}", self.name, own.join(", "));
		}

		println!(
			"On its first connect the place takes the shared code from disk. Scripts it has its own version of \
			 are pinned in its backlog first."
		);
		println!("Serve it with: wsync daemon start --project {}", file.to_string());

		Ok(())
	}
}

fn list(main_path: &Path, raw: bool) -> Result<()> {
	let dir = main_path.get_parent();
	let main = Project::load(main_path)?;

	let mut records = Vec::new();

	for (path, project) in place_files(dir)? {
		// Another game's project kept in the same folder
		if project.game_id != main.game_id {
			continue;
		}

		let file = path.get_name().to_owned();
		let name = if project.is_additional_place() {
			file.trim_end_matches(PROJECT_SUFFIX).to_owned()
		} else {
			String::from("main")
		};

		let place_ids = project.place_ids.clone();
		let shared = project.shared_roots.clone();
		let state = connection(&path);
		let outdated = outdated_paths(project)?;

		if !raw {
			println!(
				"{name:<12} {:<18} {:<13} {}",
				place_ids.iter().map(u64::to_string).collect::<Vec<_>>().join(", "),
				state,
				describe(outdated.as_deref())
			);
		}

		records.push(json!({
			"name": name,
			"projectFile": path.to_string(),
			"placeIds": place_ids,
			"main": shared.is_empty(),
			"sharedRoots": shared,
			"state": state,
			// Null until the place has connected once
			"outdated": outdated,
		}));
	}

	if raw {
		print_json(&json!({ "ok": true, "places": records }));
	}

	Ok(())
}

fn describe(outdated: Option<&[String]>) -> String {
	match outdated {
		None => String::from("never connected"),
		Some([]) => String::from("up to date"),
		Some(paths) => {
			let more = paths.len().saturating_sub(LISTED_PATHS);
			let mut text = format!(
				"{} behind: {}",
				paths.len(),
				paths.iter().take(LISTED_PATHS).cloned().collect::<Vec<_>>().join(", ")
			);

			if more > 0 {
				text.push_str(&format!(" and {more} more"));
			}

			text
		}
	}
}

/// `connected` (Studio is live), `served` (a daemon waits for Studio) or
/// `not served`
fn connection(path: &Path) -> &'static str {
	let target = Target::resolve(&Targeting {
		project: Some(path.to_owned()),
		port: None,
	});

	let Ok(target) = target else {
		return "not served";
	};

	// The port may by now belong to another project's daemon
	let hello = match client::probe_port(target.port) {
		Ok(hello) if target.canonical.as_deref() == Some(hello.canonical_project.as_str()) => hello,
		_ => return "not served",
	};

	let connected = Client::open(target, hello)
		.and_then(|client| client.request("ping", json!({})))
		.is_ok_and(|envelope| envelope.ok);

	if connected {
		"connected"
	} else {
		"served"
	}
}

/// Instances whose state on disk this place has not agreed to yet, or `None`
/// when it never connected
fn outdated_paths(project: Project) -> Result<Option<Vec<String>>> {
	let Some(base) = sync_base::SyncBase::load(&project.state_dir()).recorded() else {
		return Ok(None);
	};

	let core = Core::new(project, false)?;
	let disk = sync_base::snapshot_tree(&core.tree(), &HashSet::new());

	Ok(Some(base.differences(&disk)))
}
