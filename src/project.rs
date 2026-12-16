use anyhow::{bail, Result};
use colored::Colorize;
use rbx_dom_weak::{types::Ref, Ustr, UstrMap};
use serde::{Deserialize, Serialize};
use std::{
	collections::{BTreeMap, HashMap},
	fs, mem,
	path::{Path, PathBuf},
};

use crate::{
	config::{Config, ConfigKind},
	constants::{BACKUPS_DIR, PLACES_DIR},
	core::{
		meta::{NodePath, SyncRule},
		tree::Tree,
	},
	ext::{PathExt, ResultExt},
	glob::Glob,
	resolution::UnresolvedValue,
	util::serialize_json,
};

/// Sync scope (Design §7.0, the Studio-first ruling): what the projection
/// covers. **Code** — the default when the project file carries no `scope`
/// field — syncs exactly `Folder`, `Script`, `LocalScript` and `ModuleScript`
/// in every direction; every other class is Studio-authoritative and disk
/// files outside the projection are ignored, never deleted. **Full**
/// re-enables the whole middleware projection (the pre-ruling behavior) for
/// power users — never a UI setting. **Rojo** serves a team's Rojo 7
/// repository the way Rojo itself does (see [`rojo_compat`]): Rojo's file
/// conventions and its whole projection reach Studio, disk wins at connect,
/// and only what Rojo's own file forms can carry — scripts and folders —
/// syncs back to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
	#[default]
	Code,
	Full,
	Rojo,
}

impl Scope {
	/// The classes code scope syncs, in every direction.
	///
	/// The `StarterPlayerScripts` / `StarterCharacterScripts` containers count
	/// for the same reason `Folder` does: they are the path a script lives
	/// behind, not content of their own. Excluding them dropped every entry
	/// under `StarterPlayer` from the divergence set, so that subtree looked
	/// already in sync and its scripts were never written to disk.
	pub const CODE_CLASSES: [&'static str; 6] = [
		"Folder",
		"Script",
		"LocalScript",
		"ModuleScript",
		"StarterPlayerScripts",
		"StarterCharacterScripts",
	];

	/// `"full"` and `"rojo"` opt out; anything else (including absence) is
	/// code scope
	pub fn parse(value: Option<&str>) -> Self {
		match value {
			Some("full") => Self::Full,
			Some("rojo") => Self::Rojo,
			_ => Self::Code,
		}
	}

	pub fn as_str(&self) -> &'static str {
		match self {
			Self::Code => "code",
			Self::Full => "full",
			Self::Rojo => "rojo",
		}
	}

	pub fn is_code(&self) -> bool {
		matches!(self, Self::Code)
	}

	pub fn is_rojo(&self) -> bool {
		matches!(self, Self::Rojo)
	}

	/// Whether Studio-side instances of `class` may be written to disk. Rojo
	/// scope writes back only what Rojo's file forms carry — the code classes
	pub fn allows_class(&self, class: &str) -> bool {
		match self {
			Self::Full => true,
			Self::Code | Self::Rojo => Self::CODE_CLASSES.contains(&class),
		}
	}

	/// Whether a connect compares instances of `class`. Rojo scope compares
	/// everything its projection holds: disk wins every difference, model
	/// files included
	pub fn compares_class(&self, class: &str) -> bool {
		match self {
			Self::Full | Self::Rojo => true,
			Self::Code => Self::CODE_CLASSES.contains(&class),
		}
	}
}

/// Environment flag the `rwsync` entry point sets so every command it runs
/// (and every daemon it starts) serves its project in Rojo scope
pub const ROJO_COMPAT_ENV: &str = "WSYNC_ROJO_COMPAT";

/// The game a Rojo-scope workspace serves (`rojo_game_id` in its own
/// `wsync.toml`), when Rojo scope is on and one is recorded
pub fn rojo_game_id() -> Option<u64> {
	if !rojo_compat() {
		return None;
	}

	let config = Config::new();

	(matches!(config.kind(), ConfigKind::Workspace(_)) && config.rojo_game_id != 0).then_some(config.rojo_game_id)
}

/// Whether this process serves projects the way Rojo does. Rojo scope is
/// never on by default and never detected: only the `rwsync` entry point, or
/// `rojo_compat = true` in the project's own `wsync.toml`, turns it on — the
/// global config cannot, so no other project is ever affected
pub fn rojo_compat() -> bool {
	if std::env::var_os(ROJO_COMPAT_ENV).is_some_and(|value| value == "1") {
		return true;
	}

	let config = Config::new();

	config.rojo_compat && matches!(config.kind(), ConfigKind::Workspace(_))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProjectPath {
	Required(PathBuf),
	Optional { optional: PathBuf },
}

impl ProjectPath {
	pub fn path(&self) -> &Path {
		match self {
			ProjectPath::Required(path) => path.as_ref(),
			ProjectPath::Optional { optional } => optional.as_ref(),
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectNode {
	#[serde(rename = "$className", skip_serializing_if = "Option::is_none")]
	pub class_name: Option<Ustr>,
	#[serde(rename = "$path", skip_serializing_if = "Option::is_none")]
	pub path: Option<ProjectPath>,
	#[serde(flatten)]
	pub tree: BTreeMap<String, ProjectNode>,

	#[serde(rename = "$properties", default, skip_serializing_if = "HashMap::is_empty")]
	pub properties: UstrMap<UnresolvedValue>,
	#[serde(rename = "$attributes", skip_serializing_if = "Option::is_none")]
	pub attributes: Option<UnresolvedValue>,
	#[serde(rename = "$tags", default, skip_serializing_if = "Vec::is_empty")]
	pub tags: Vec<String>,

	#[serde(
		rename = "$keepUnknowns",
		alias = "$ignoreUnknownInstances",
		default,
		skip_serializing_if = "Option::is_none"
	)]
	pub keep_unknowns: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SyncbackSettings {
	#[serde(alias = "excludeGlobs", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_globs: Vec<Glob>,

	#[serde(alias = "skipInstanceNames", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_names: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_classes: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_properties: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Project {
	#[serde(default = "default_project_name")]
	pub name: String,
	#[serde(rename = "tree")]
	pub node: ProjectNode,

	#[serde(alias = "serveAddress", skip_serializing_if = "Option::is_none")]
	pub host: Option<String>,
	#[serde(alias = "servePort", skip_serializing_if = "Option::is_none")]
	pub port: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(alias = "servePlaceIds", default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,
	/// WSync extension (Design §4.5): the roots this place shares with the
	/// game's other places. Their code lives on disk, so the place's first
	/// connect takes it from there instead of writing Studio's copy over it.
	/// Set on the project file of every additional place, never on the main one
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub shared_roots: Vec<String>,
	/// WSync extension (Design §4.3): creator context for Open Cloud commands
	#[serde(skip_serializing_if = "Option::is_none")]
	pub group_id: Option<u64>,

	/// Sync scope (Design §7.0): `"code"` (the default when absent) or
	/// `"full"`. Read through [`Project::scope`], never directly
	#[serde(skip_serializing_if = "Option::is_none")]
	pub scope: Option<String>,

	#[serde(alias = "globIgnorePaths", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_globs: Vec<Glob>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub sync_rules: Vec<SyncRule>,

	#[serde(skip_serializing_if = "Option::is_none")]
	pub syncback: Option<SyncbackSettings>,

	/// Ignored outside Rojo scope: WSync's own suffixes (`.server` /
	/// `.client` / `.local` / `.runserver`) fully encode script class +
	/// RunContext, so there is no script mode to flag. Rojo scope honors it
	/// exactly as Rojo does (see [`Project::emit_legacy_scripts`])
	#[serde(alias = "emitLegacyScripts", skip_serializing_if = "Option::is_none")]
	pub legacy_scripts: Option<bool>,

	#[serde(skip)]
	pub path: PathBuf,
	#[serde(skip)]
	pub workspace_dir: PathBuf,
}

impl Project {
	pub fn load(project_path: &Path) -> Result<Self> {
		let project = fs::read_to_string(project_path)?;
		let mut project: Project = serde_json::from_str(&project).with_desc(|| {
			format!(
				"Failed to parse project at {}",
				project_path.display().to_string().bold()
			)
		})?;

		// A project file with WSync's own `scope` field is a WSync project (Rojo
		// itself refuses that field): Rojo scope never serves one, so running
		// `rwsync` in the wrong directory cannot change how it syncs
		if project.scope.is_some() && rojo_compat() {
			bail!(
				"{} is a WSync project (it sets \"scope\"), not a team Rojo project. Rojo mode only serves Rojo \
				 projects; use `wsync` here",
				project_path.display()
			);
		}

		// Rojo scope: the game this checkout serves is recorded locally (the
		// project file is the team's), so the plugin's strict GameId match
		// finds the daemon for that game's places and no other
		if project.game_id.is_none() {
			project.game_id = rojo_game_id();
		}

		let workspace_dir = project_path.get_parent();

		project_path.clone_into(&mut project.path);
		workspace_dir.clone_into(&mut project.workspace_dir);

		Ok(project)
	}

	pub fn save(&self, path: &Path) -> Result<()> {
		fs::write(path, serialize_json(self)?)?;

		Ok(())
	}

	pub fn reload(&mut self) -> Result<&Self> {
		let new = Self::load(&self.path)?;

		drop(mem::replace(self, new));

		Ok(self)
	}

	pub fn is_place(&self) -> bool {
		if let Some(class) = &self.node.class_name {
			class == "DataModel"
		} else {
			false
		}
	}

	/// The project's sync scope (Design §7.0): code-first unless the project
	/// file explicitly opts into `"scope": "full"`. Rojo compatibility
	/// ([`rojo_compat`]) outranks the field: a team's Rojo project file is
	/// theirs and carries no WSync settings, and `build`/`sourcemap` must
	/// project it exactly as Rojo would
	pub fn scope(&self) -> Scope {
		if rojo_compat() {
			return Scope::Rojo;
		}

		Scope::parse(self.scope.as_deref())
	}

	/// Whether this is the project file of an additional place of a game
	pub fn is_additional_place(&self) -> bool {
		!self.shared_roots.is_empty()
	}

	/// Where this project keeps its sync base, backlog and backups. Every
	/// additional place has its own: they run beside each other in one
	/// workspace, and what one place last agreed on says nothing about another
	pub fn state_dir(&self) -> PathBuf {
		let root = self.workspace_dir.join(BACKUPS_DIR);

		if !self.is_additional_place() {
			return root;
		}

		let file = self.path.get_name();

		root.join(PLACES_DIR)
			.join(file.strip_suffix(".project.json").unwrap_or(file))
	}

	/// Whether a connect from `place_id` may sync with this project. A project
	/// that names its places only ever syncs with those
	pub fn accepts_place(&self, place_id: u64) -> bool {
		place_id == 0 || self.place_ids.is_empty() || self.place_ids.contains(&place_id)
	}

	/// Rojo's `emitLegacyScripts` (default true): whether `.server`/`.client`
	/// files are the classic `Script`/`LocalScript` or RunContext scripts.
	/// Only Rojo scope reads it; WSync's own suffixes encode RunContext
	pub fn emit_legacy_scripts(&self) -> bool {
		self.legacy_scripts.unwrap_or(true)
	}

	pub fn is_ts(&self) -> bool {
		for glob in &self.ignore_globs {
			if glob.matches("**/tsconfig.json") {
				return true;
			}

			if glob.matches("**/package.json") {
				return true;
			}
		}

		fn walk(node: &ProjectNode) -> bool {
			if node.path.as_ref().is_some_and(|p| p.path().ends_with("@rbxts")) {
				return true;
			}

			for node in node.tree.values() {
				if walk(node) {
					return true;
				}
			}

			false
		}

		walk(&self.node)
	}

	pub fn is_wally(&self) -> bool {
		fn walk(node: &ProjectNode) -> bool {
			if node.path.as_ref().is_some_and(|p| p.path() == Path::new("Packages")) {
				return true;
			}

			for node in node.tree.values() {
				if walk(node) {
					return true;
				}
			}

			false
		}

		walk(&self.node)
	}

	pub fn find_node_by_path(&mut self, node_path: &NodePath) -> Option<&mut ProjectNode> {
		let mut node = &mut self.node;

		for name in node_path.iter() {
			node = node.tree.get_mut(name)?;
		}

		Some(node)
	}
}

pub fn resolve(path: PathBuf) -> Result<PathBuf> {
	let path = path.resolve()?;

	if path.is_file() || path.get_name().ends_with(".project.json") {
		return Ok(path);
	}

	if Config::new().smart_paths {
		let path = path.with_file_name(path.get_name().to_owned() + ".project.json");

		if path.exists() {
			return Ok(path);
		}
	}

	let default_project = path.join("default.project.json");

	if default_project.exists() {
		return Ok(default_project);
	}

	let glob = path.clone().join("*.project.json");

	if let Some(path) = Glob::from_path(&glob)?.first() {
		Ok(path)
	} else {
		Ok(default_project)
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetails {
	version: String,
	name: String,
	game_id: Option<u64>,
	place_ids: Vec<u64>,
	root_refs: Vec<Ref>,
}

impl ProjectDetails {
	pub fn from_project(project: &Project, tree: &Tree) -> Self {
		Self {
			version: env!("CARGO_PKG_VERSION").to_owned(),

			name: project.name.clone(),
			game_id: project.game_id,
			place_ids: project.place_ids.clone(),

			root_refs: if project.is_place() {
				tree.place_root_refs().to_owned()
			} else {
				vec![tree.root_ref()]
			},
		}
	}

	/// Overrides the reported version (used by msgpack `GET /details` to
	/// advertise `ARGON_COMPAT_VERSION` when `compat_argon` is enabled)
	pub fn with_version(mut self, version: &str) -> Self {
		version.clone_into(&mut self.version);
		self
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	pub fn game_id(&self) -> Option<u64> {
		self.game_id
	}

	pub fn place_ids(&self) -> &[u64] {
		&self.place_ids
	}

	pub fn root_refs(&self) -> &[Ref] {
		&self.root_refs
	}
}

fn default_project_name() -> String {
	String::from("default")
}
