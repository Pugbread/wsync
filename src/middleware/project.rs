use anyhow::{bail, Result};
use colored::Colorize;
use log::error;
use path_clean::PathClean;
use rbx_dom_weak::{types::Tags, ustr, HashMapExt, UstrMap};
use std::path::Path;

use super::{new_snapshot_mapped, SnapshotFrame};
use crate::{
	core::{
		meta::{Context, Meta, NodePath, Source},
		snapshot::Snapshot,
	},
	ext::PathExt,
	middleware::helpers,
	project::{Project, ProjectNode, ProjectPath},
	util,
	vfs::Vfs,
	wsync_warn,
};

#[profiling::function]
pub fn read_project(path: &Path, parent_context: Option<&Context>, vfs: &Vfs) -> Result<Snapshot> {
	let project: Project = Project::load(path)?;

	vfs.watch(path, false)?;

	let mut meta = Meta::from_project(&project);

	// A nested project file without its own `scope` field inherits the
	// serving root's scope instead of re-defaulting to code (Design §7.0)
	if project.scope.is_none() {
		if let Some(parent) = parent_context {
			meta.context.set_scope(parent.scope());
		}
	}

	let mut snapshot = new_snapshot_node(
		&project.name,
		path,
		project.node,
		NodePath::new(),
		None,
		&meta.context,
		vfs,
	)?;

	snapshot.meta.source.add_project(path);

	Ok(snapshot)
}

/// Rojo's `infer_class_name`: a class a project node takes from its name and
/// its parent's class when neither `$className` nor `$path` gives one
fn rojo_inferred_class(name: &str, parent_class: Option<&str>) -> Option<String> {
	match parent_class? {
		"DataModel" => util::is_service(name).then(|| name.to_owned()).filter(|_| {
			// `is_service` also admits the StarterPlayer containers, which
			// Rojo only infers under StarterPlayer
			name != "StarterPlayerScripts" && name != "StarterCharacterScripts"
		}),
		"StarterPlayer" => matches!(name, "StarterPlayerScripts" | "StarterCharacterScripts").then(|| name.to_owned()),
		"Workspace" => (name == "Terrain").then(|| name.to_owned()),
		_ => None,
	}
}

/// Snapshot of one project node. `parent_class` is the class of the
/// instance the node sits under (`None` for the tree root), which Rojo scope
/// infers classes from exactly as Rojo does
#[profiling::function]
pub fn new_snapshot_node(
	name: &str,
	path: &Path,
	node: ProjectNode,
	node_path: NodePath,
	parent_class: Option<&str>,
	context: &Context,
	vfs: &Vfs,
) -> Result<Snapshot> {
	// Nested nodes and their `$path` targets count toward the walk's depth
	// guard like directories do: a `$path` naming an ancestor directory is a
	// cycle, and must fail instead of overflowing the stack
	let _frame = SnapshotFrame::enter(path, || {
		format!("snapshotting project node {node_path} of {}", path.display())
	})?;

	let rojo = context.scope().is_rojo();

	// Rojo accepts both when `$path` is a folder: the node's class replaces
	// `Folder` (checked against the path's snapshot below)
	if node.class_name.is_some() && node.path.is_some() && !rojo {
		bail!("Failed to load project: $className and $path cannot be set at the same time");
	}

	let class = if let Some(class_name) = &node.class_name {
		class_name.to_owned()
	} else if rojo {
		rojo_inferred_class(name, parent_class).unwrap_or_else(|| String::from("Folder"))
	} else if util::is_service(name) {
		name.to_owned()
	} else {
		String::from("Folder")
	};

	let properties = {
		let mut properties = UstrMap::new();

		for (property, value) in &node.properties {
			match value.clone().resolve(&class, property) {
				Ok(value) => {
					properties.insert(*property, value);
				}
				Err(err) => {
					error!(
						"Failed to parse property: {} at {}, JSON path: {}",
						err,
						path.display(),
						node_path
					);
				}
			}
		}

		if let Some(attributes) = &node.attributes {
			match attributes.clone().resolve(&class, "Attributes") {
				Ok(value) => {
					properties.insert(ustr("Attributes"), value);
				}
				Err(err) => {
					error!(
						"Failed to parse attributes: {} at {}, JSON path: {}",
						err,
						path.display(),
						node_path
					);
				}
			}
		}

		if !node.tags.is_empty() {
			properties.insert(ustr("Tags"), Tags::from(node.tags.clone()).into());
		}

		properties
	};

	// Rojo: an explicit `$ignoreUnknownInstances` wins; unset, it is true
	// only for a node without `$path` (a `$path` node keeps what its folder's
	// `init.meta.json` says)
	let keep_unknowns = if rojo {
		node.keep_unknowns.unwrap_or(node.path.is_none())
	} else {
		node.keep_unknowns.unwrap_or_else(|| util::is_service(&class))
	};

	let mut meta = Meta::new()
		.with_source(Source::project(name, path, node.clone(), node_path.clone()))
		.with_context(context)
		.with_keep_unknowns(keep_unknowns);

	if class == "MeshPart" {
		meta.set_mesh_source(helpers::save_mesh(&properties));
	}

	let mut snapshot = Snapshot::new()
		.with_name(name)
		.with_class(&class)
		.with_properties(properties)
		.with_meta(meta);

	if let Some(path_node) = node.path {
		let path = path.with_file_name(path_node.path()).clean();

		if vfs.exists(&path) {
			vfs.watch(&path, vfs.is_dir(&path))?;

			if let Some(mut path_snapshot) = new_snapshot_mapped(&path, context, vfs)? {
				if rojo && path_snapshot.class != "Folder" {
					if let Some(class_name) = &node.class_name {
						if *class_name != path_snapshot.class {
							bail!(
								"ClassName for Instance \"{name}\" was specified in both the project file (as \"{class_name}\") and from the filesystem (as \"{}\"). If $className and $path are both set, $path must refer to a Folder. Project path: {}",
								path_snapshot.class,
								path.display()
							);
						}
					}
				}

				path_snapshot.extend_properties(snapshot.properties);
				path_snapshot.set_name(&snapshot.name);

				if path_snapshot.class == "Folder" {
					path_snapshot.set_class(&snapshot.class);
				}

				// We want to keep the original inner source
				// but with addition of new relevant paths
				snapshot
					.meta
					.source
					.extend_relevant(path_snapshot.meta.source.relevant().to_owned());

				path_snapshot.meta.set_source(snapshot.meta.source);

				let keep_unknowns = if rojo {
					node.keep_unknowns.unwrap_or(path_snapshot.meta.keep_unknowns)
				} else {
					path_snapshot.meta.keep_unknowns || snapshot.meta.keep_unknowns
				};

				path_snapshot.meta.set_keep_unknowns(keep_unknowns);

				snapshot = path_snapshot;
			}
		} else if let ProjectPath::Required(_) = path_node {
			// Rojo builds a node whose `$path` is missing as long as the node
			// has a class (an empty folder git never committed) and says
			// nothing about it; so does Rojo scope
			let rojo_builds_it = rojo && (node.class_name.is_some() || snapshot.class != "Folder");

			if !rojo_builds_it {
				wsync_warn!(
					"Path specified in the project does not exist: {}. Please create this path and restart WSync \
					to watch for file changes in this path or remove it from the project to suppress this warning",
					path.to_string().bold()
				);
			}
		}
	}

	for (node_name, node) in node.tree {
		let node_path = node_path.join(&node_name);
		let parent_class = snapshot.class.to_string();
		let child = new_snapshot_node(&node_name, path, node, node_path, Some(&parent_class), context, vfs)?;

		snapshot.add_child(child);
	}

	Ok(snapshot)
}
