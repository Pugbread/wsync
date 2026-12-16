use anyhow::{anyhow, bail, Context as AnyhowContext, Result};
use log::{debug, error, trace, warn};
use path_clean::PathClean;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, HashMapExt, Instance, Ustr, UstrMap,
};
use std::path::{Path, PathBuf};

use crate::{
	config::Config,
	core::{
		helpers::{
			reshape::{self, Reshape},
			rojo,
			syncback::{rename_path, serialize_properties, validate_properties, verify_name, verify_path},
		},
		meta::{Meta, NodePath, Source, SourceEntry, SourceKind},
		snapshot::{AddedSnapshot, Snapshot, UpdatedSnapshot},
		tree::Tree,
	},
	crash_handler,
	ext::PathExt,
	middleware::{
		data::{self, write_original_name},
		dir, stack_position, Middleware, MAX_MODEL_DEPTH, SNAPSHOT_STACK_BUDGET,
	},
	project::{Project, ProjectNode},
	util,
	vfs::Vfs,
	Properties,
};

macro_rules! filter_warn {
	($id:expr) => {
		warn!("Instance {} does not pass syncback filter! Skipping..", $id);
	};
	($id:expr, $path:expr) => {
		warn!(
			"Path: {} (source of instance: {}) does not pass syncback filter! Skipping..",
			$path.display(),
			$id
		);
	};
}

/// How far a recursive write has descended into a Studio-sent subtree.
/// Subtrees are written one level per instance, so a pathologically deep one
/// must fail with an error rather than overflow the processor thread's stack
/// (which aborts the daemon without a word). Both halves of the snapshot
/// walk's guard apply: a level count, and a stack budget measured from where
/// the write began — debug frames here are large enough that the count alone
/// would not fit a 2 MiB stack
#[derive(Clone, Copy)]
struct Nesting {
	depth: usize,
	base: usize,
}

impl Nesting {
	fn root() -> Self {
		Self {
			depth: 0,
			base: stack_position(),
		}
	}

	fn child(self) -> Self {
		Self {
			depth: self.depth + 1,
			..self
		}
	}

	fn check(self, name: &str) -> Result<()> {
		let stack = self.base.saturating_sub(stack_position());

		if self.depth > MAX_MODEL_DEPTH || stack > SNAPSHOT_STACK_BUDGET {
			bail!(
				"Instance {name} is nested deeper than this write can follow ({} levels, {} KiB of stack) below the added subtree's root; refusing to write it",
				self.depth,
				stack / 1024
			);
		}

		Ok(())
	}
}

/// What an instance's disk form is, for the Rojo scope messages that explain
/// why a Studio change stays in Studio
fn describe_source(meta: &Meta) -> String {
	match meta.source.get() {
		SourceKind::Path(path) => format!("({})", path.display()),
		SourceKind::Project(name, path, _, _) => format!(
			"({name}, declared in {} without $path; Rojo scope never edits the project file)",
			path.display()
		),
		SourceKind::None => String::from("(part of a model file)"),
	}
}

pub fn apply_addition(snapshot: AddedSnapshot, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Adding {:?} with parent {:?}", snapshot.id, snapshot.parent);

	let _breadcrumb = crash_handler::breadcrumb(format!(
		"applying the Studio addition of {} ({}) under {:?}",
		snapshot.name, snapshot.class, snapshot.parent
	));

	if !tree.exists(snapshot.parent) {
		warn!(
			"Attempted to add instance: {:?} whose parent doesn't exist: {:?}",
			snapshot.id, snapshot.parent
		);
		return Ok(());
	}

	let parent_id = snapshot.parent;
	let mut snapshot = Snapshot::from(snapshot);
	let mut parent_meta = tree.get_meta(parent_id).unwrap().clone();
	let filter = parent_meta.context.syncback_filter();

	if filter.matches_name(&snapshot.name) || filter.matches_class(&snapshot.class) {
		filter_warn!(snapshot.id);
		return Ok(());
	}

	// Code scope (Design §7.0): classes outside the projection are
	// Studio-authoritative — never written to disk, skipped without error
	if !parent_meta.context.scope().allows_class(&snapshot.class) {
		debug!(
			"Skipping addition of {} ({}): class is outside the code-scope projection",
			snapshot.name, snapshot.class
		);
		return Ok(());
	}

	// Rojo scope writes only into folders and script files (see
	// `helpers::rojo`): anything added under a model file, a data module or a
	// project node without `$path` stays in Studio
	if parent_meta.context.scope().is_rojo() && !rojo::writable_source(&parent_meta) {
		warn!(
			"Not writing {} ({}) to disk: its parent {} is not a folder or script file, and Rojo scope only writes those",
			snapshot.name,
			snapshot.class,
			describe_source(&parent_meta)
		);
		return Ok(());
	}

	snapshot.properties = validate_properties(snapshot.properties, filter);

	fn locate_instance_data(is_dir: bool, path: &Path, snapshot: &Snapshot, parent_meta: &Meta) -> Result<PathBuf> {
		parent_meta
			.context
			.sync_rules_of_type(&Middleware::InstanceData, true)
			.iter()
			.find_map(|rule| rule.locate(path, &snapshot.name, is_dir))
			.with_context(|| format!("Failed to locate data path for parent: {}", path.display()))
	}

	fn write_instance(
		has_children: bool,
		path: &mut PathBuf,
		snapshot: &mut Snapshot,
		parent_meta: &Meta,
		vfs: &Vfs,
	) -> Result<Option<Meta>> {
		let mut meta = snapshot.meta.clone().with_context(&parent_meta.context);
		let filter = parent_meta.context.syncback_filter();
		let mut properties = snapshot.properties.clone();

		// Properties always ride along: for a `Script` the middleware consumes
		// RunContext and encodes it in the file suffix
		if let Some(middleware) =
			Middleware::from_class_in(&parent_meta.context, &snapshot.class, Some(&mut properties))
		{
			let mut file_path = parent_meta
				.context
				.sync_rules_of_type(&middleware, true)
				.iter()
				.find_map(|rule| rule.locate(path, &snapshot.name, has_children))
				.with_context(|| format!("Failed to locate file path for parent: {}", path.display()))?;

			if has_children {
				if filter.matches_path(path) {
					filter_warn!(snapshot.id, path);
					return Ok(None);
				}

				if !verify_path(path, &mut snapshot.name, &mut meta, vfs) {
					return Ok(None);
				}

				dir::write_dir(path, vfs)?;

				meta.set_source(Source::child_file(path, &file_path));
			} else {
				if !verify_path(&mut file_path, &mut snapshot.name, &mut meta, vfs) {
					return Ok(None);
				}

				meta.set_source(Source::file(&file_path));
			}

			if filter.matches_path(&file_path) {
				filter_warn!(snapshot.id, &file_path);
				return Ok(None);
			}

			let properties = middleware.write(properties, &file_path, vfs)?;

			// Leftover properties the file cannot carry (attributes, tags,
			// RunContext.Plugin) go to the data sidecar in every scope —
			// `write_data` writes nothing when there is nothing left. Rojo
			// scope's leftover is at most a RunContext, written Rojo's way
			{
				let data_path = locate_instance_data(has_children, path, snapshot, parent_meta)?;

				if filter.matches_path(&data_path) {
					filter_warn!(snapshot.id, &data_path);
				} else if parent_meta.context.scope().is_rojo() {
					let data_path = rojo::write_meta(&data_path, &properties, vfs)?;
					meta.source.set_data(data_path);
				} else {
					let data_path = data::write_data(true, &snapshot.class, properties, &data_path, &meta, vfs)?;
					meta.source.set_data(data_path);
				}
			}
		} else {
			if filter.matches_path(path) {
				filter_warn!(snapshot.id, path);
				return Ok(None);
			}

			if !verify_path(path, &mut snapshot.name, &mut meta, vfs) {
				return Ok(None);
			}

			dir::write_dir(path, vfs)?;

			meta.set_source(Source::directory(path));

			// A Rojo folder is just the directory
			if !parent_meta.context.scope().is_rojo() {
				let data_path = locate_instance_data(true, path, snapshot, parent_meta)?;

				if filter.matches_path(&data_path) {
					filter_warn!(snapshot.id, &data_path);
				} else {
					let data_path = data::write_data(false, &snapshot.class, properties, &data_path, &meta, vfs)?;
					meta.source.set_data(data_path);
				}
			}
		}

		Ok(Some(meta))
	}

	fn add_non_project_instances(
		parent_id: Ref,
		parent_path: &Path,
		mut snapshot: Snapshot,
		parent_meta: &mut Meta,
		tree: &mut Tree,
		vfs: &Vfs,
		nesting: Nesting,
	) -> Result<Source> {
		nesting.check(&snapshot.name)?;

		// Code scope: nested out-of-projection children are skipped whole
		// (their subtrees stay Studio-authoritative)
		if !parent_meta.context.scope().allows_class(&snapshot.class) {
			debug!(
				"Skipping addition of {} ({}): class is outside the code-scope projection",
				snapshot.name, snapshot.class
			);
			return Ok(parent_meta.source.clone());
		}

		// Rojo scope: the name must already be a file name Rojo accepts (no
		// `originalName` sanitizing — Rojo cannot read it back), the class
		// must have a Rojo file form, and only what that form carries is
		// written or remembered (see `helpers::rojo`)
		if parent_meta.context.scope().is_rojo() {
			if let Some(reason) = rojo::invalid_file_name(&snapshot.name) {
				warn!(
					"Not writing {} ({}) to disk: {reason}; Rojo scope never renames an instance to fit",
					snapshot.name, snapshot.class
				);
				return Ok(parent_meta.source.clone());
			}

			if util::is_script(&snapshot.class)
				&& Middleware::from_class_in(&parent_meta.context, &snapshot.class, None).is_none()
			{
				warn!(
					"Not writing {} ({}) to disk: with emitLegacyScripts off, Rojo has no file form for it",
					snapshot.name, snapshot.class
				);
				return Ok(parent_meta.source.clone());
			}

			snapshot.properties = rojo::carried_properties(&snapshot.class, &snapshot.properties);
		}

		// Read once, not held: the reshape below reads the config again
		let rojo_mode = Config::new().rojo_mode;

		let mut parent_path = parent_path.to_owned();

		// Transform parent instance source from file to folder
		let parent_source = if vfs.is_file(&parent_path) {
			let sync_rule = parent_meta
				.context
				.sync_rules()
				.iter()
				.filter(|rule| {
					if let Some(pattern) = rule.child_pattern.as_ref() {
						!((pattern.as_str().starts_with(".src") || pattern.as_str().ends_with(".data.json"))
							&& rojo_mode)
					} else {
						true
					}
				})
				.find(|rule| rule.matches(&parent_path))
				.with_context(|| format!("Failed to find sync rule for path: {}", parent_path.display()))?
				.clone();

			let name = sync_rule.get_name(&parent_path);
			let mut folder_path = parent_path.with_file_name(&name);

			// An empty folder of that name is what an interrupted reshape
			// used to leave; it holds nothing, so it must not block this one
			if reshape::is_empty_dir(&folder_path, vfs)? {
				debug!("Removing the empty leftover folder {}", folder_path.display());
				vfs.remove(&folder_path)?;
			}

			if !verify_path(&mut folder_path, &mut snapshot.name, parent_meta, vfs) {
				return Ok(parent_meta.source.clone());
			}

			let file_path = sync_rule
				.locate(&folder_path, &name, true)
				.with_context(|| format!("Failed to locate file path for parent: {}", folder_path.display()))?;

			let data_paths = if let Some(data) = parent_meta.source.get_data() {
				let new_path = parent_meta
					.context
					.sync_rules_of_type(&Middleware::InstanceData, true)
					.iter()
					.find_map(|rule| rule.locate(&folder_path, &name, true))
					.with_context(|| format!("Failed to locate data path for parent: {}", folder_path.display()))?;

				Some((data.path().to_owned(), new_path))
			} else {
				None
			};

			let mut source = Source::child_file(&folder_path, &file_path);
			let mut moves = vec![(parent_path.clone(), file_path.clone())];

			if let Some((old_data, new_data)) = data_paths {
				source.add_data(&new_data);
				moves.push((old_data, new_data));
			}

			// Script and sidecar move as one crash-safe transaction: a crash
			// can no longer leave `X.luau` beside `X/` (see `reshape`)
			Reshape::to_folder(&parent_path, &folder_path, moves, vfs)?.run(vfs)?;

			parent_path = folder_path;

			source
		} else {
			parent_meta.source.clone()
		};

		if !verify_name(&mut snapshot.name, &mut snapshot.meta) {
			return Ok(parent_source);
		}

		let mut path = parent_path.join(&snapshot.name);

		if snapshot.children.is_empty() {
			if let Some(meta) = write_instance(false, &mut path, &mut snapshot, parent_meta, vfs)? {
				let snapshot = snapshot.with_meta(meta);

				tree.insert_instance_with_ref(snapshot, parent_id);
			}
		} else if let Some(mut meta) = write_instance(true, &mut path, &mut snapshot, parent_meta, vfs)? {
			// The tree consumes just this node. Move its descendants into the
			// next level instead of cloning the entire subtree at each depth.
			let id = snapshot.id;
			let children = std::mem::take(&mut snapshot.children);
			tree.insert_instance_with_ref(snapshot.with_meta(meta.clone()), parent_id);

			for mut child in children {
				child.properties = validate_properties(child.properties, meta.context.syncback_filter());
				add_non_project_instances(id, &path, child, &mut meta, tree, vfs, nesting.child())?;
			}
		}

		Ok(parent_source)
	}

	#[allow(clippy::too_many_arguments)]
	fn add_project_instances(
		parent_id: Ref,
		path: &Path,
		node_path: NodePath,
		mut snapshot: Snapshot,
		parent_node: &mut ProjectNode,
		parent_meta: &Meta,
		tree: &mut Tree,
		nesting: Nesting,
	) -> Result<()> {
		nesting.check(&snapshot.name)?;

		if !parent_meta.context.scope().allows_class(&snapshot.class) {
			debug!(
				"Skipping project-node addition of {} ({}): class is outside the code-scope projection",
				snapshot.name, snapshot.class
			);
			return Ok(());
		}

		let mut node = ProjectNode {
			class_name: Some(snapshot.class),
			properties: serialize_properties(&snapshot.class, snapshot.properties.clone()),
			..ProjectNode::default()
		};

		if snapshot.meta.keep_unknowns {
			node.keep_unknowns = Some(true);
		}

		let node_path = node_path.join(&snapshot.name);
		let source = Source::project(&snapshot.name, path, node.clone(), node_path.clone());
		let meta = snapshot
			.meta
			.clone()
			.with_context(&parent_meta.context)
			.with_source(source);

		let name = snapshot.name.clone();
		let children = std::mem::take(&mut snapshot.children);
		tree.insert_instance_with_ref(snapshot.with_meta(meta), parent_id);

		let filter = parent_meta.context.syncback_filter();

		for mut child in children {
			child.properties = validate_properties(child.properties, filter);
			add_project_instances(
				parent_id,
				path,
				node_path.clone(),
				child,
				&mut node,
				parent_meta,
				tree,
				nesting.child(),
			)?;
		}

		parent_node.tree.insert(name, node);

		Ok(())
	}

	let nesting = Nesting::root();

	match parent_meta.source.get().clone() {
		SourceKind::Path(path) => {
			let parent_source =
				add_non_project_instances(parent_id, &path, snapshot, &mut parent_meta, tree, vfs, nesting)?;

			parent_meta.set_source(parent_source);
			tree.update_meta(parent_id, parent_meta);
		}
		SourceKind::Project(name, path, node, node_path) => {
			if let Some(custom_path) = &node.path {
				let custom_path = path.with_file_name(custom_path.path()).clean();

				let parent_source =
					add_non_project_instances(parent_id, &custom_path, snapshot, &mut parent_meta, tree, vfs, nesting)?;

				let parent_source = Source::project(&name, &path, *node, node_path.clone())
					.with_relevant(parent_source.relevant().to_owned());

				parent_meta.set_source(parent_source);
				tree.update_meta(parent_id, parent_meta);
			} else {
				let mut project = Project::load(&path)?;

				let node = project
					.find_node_by_path(&node_path)
					.context(format!("Failed to find project node with path {node_path:?}"))?;

				add_project_instances(
					parent_id,
					&path,
					node_path.clone(),
					snapshot,
					node,
					&parent_meta,
					tree,
					nesting,
				)?;

				project.save(&path)?;
			}
		}
		SourceKind::None => panic!(
			"Attempted to add instance whose parent has no source: {:?}",
			snapshot.id
		),
	}

	Ok(())
}

pub fn apply_update(snapshot: UpdatedSnapshot, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Updating {:?}", snapshot.id);

	let _breadcrumb = crash_handler::breadcrumb(format!(
		"applying the Studio update of {:?} ({})",
		snapshot.id,
		tree.get_meta(snapshot.id)
			.and_then(|meta| meta.source.get().path().map(|path| path.display().to_string()))
			.unwrap_or_else(|| "no source".into())
	));

	if let Some(instance) = tree.get_instance(snapshot.id) {
		let context = &tree.get_meta(snapshot.id).unwrap().context;
		let filter = context.syncback_filter();

		// Code scope: instances of out-of-projection classes never reach the
		// tree, but fail closed if one does — they are Studio-authoritative
		if !context.scope().allows_class(&instance.class) {
			debug!(
				"Skipping update of {} ({}): class is outside the code-scope projection",
				instance.name, instance.class
			);
			return Ok(());
		}

		if filter.matches_name(&instance.name) || filter.matches_class(&instance.class) {
			filter_warn!(snapshot.id);
			return Ok(());
		}

		if snapshot.name.as_ref().is_some_and(|name| filter.matches_name(name)) {
			filter_warn!(snapshot.id);
			return Ok(());
		}

		if snapshot.class.as_ref().is_some_and(|class| filter.matches_class(class)) {
			filter_warn!(snapshot.id);
			return Ok(());
		}

		// Rojo scope: an instance inside a model file, a data module or a
		// value keeps its Studio edit in Studio (see `helpers::rojo`)
		let meta = tree.get_meta(snapshot.id).unwrap();

		if context.scope().is_rojo() && !rojo::writable_source(meta) {
			debug!(
				"Not writing the Studio edit of {} ({}) to disk: {} is not a folder or script file",
				instance.name,
				instance.class,
				describe_source(meta)
			);
			return Ok(());
		}
	} else {
		warn!("Attempted to update instance that doesn't exist: {:?}", snapshot.id);
		return Ok(());
	}

	let mut meta = tree.get_meta(snapshot.id).unwrap().clone();
	let instance = tree.get_instance_mut(snapshot.id).unwrap();

	fn locate_instance_data(name: &str, path: &Path, meta: &Meta, vfs: &Vfs) -> Option<PathBuf> {
		let data_path = if let Some(data) = meta.source.get_data() {
			Some(data.path().to_owned())
		} else {
			meta.context
				.sync_rules_of_type(&Middleware::InstanceData, true)
				.iter()
				.find_map(|rule| rule.locate(path, name, vfs.is_dir(path)))
		};

		if data_path.is_none() {
			warn!("Failed to locate instance data for {}", path.display())
		}

		data_path
	}

	fn update_non_project_properties(
		path: &Path,
		properties: Properties,
		instance: &mut Instance,
		meta: &mut Meta,
		vfs: &Vfs,
	) -> Result<()> {
		let filter = meta.context.syncback_filter();

		if filter.matches_path(path) {
			filter_warn!(instance.referent(), path);
			return Ok(());
		}

		let mut properties = validate_properties(properties, filter);
		let rojo = meta.context.scope().is_rojo();

		// Rojo scope writes only what Rojo's files carry and remembers only
		// that, so the tree keeps matching disk: every other property keeps
		// its last value (from disk) instead of taking Studio's
		let remembered = if rojo {
			let carried = rojo::carried_properties(&instance.class, &properties);
			let mut remembered = instance.properties.clone();

			remembered.extend(carried.clone());
			properties = carried;

			// Nothing Rojo carries changed (an attribute edit, a toggle of
			// `Enabled`): there is nothing to write
			if instance.class.as_str() == "Folder" || properties.is_empty() {
				return Ok(());
			}

			Some(remembered)
		} else {
			None
		};

		// Properties always ride along: for a `Script` the middleware consumes
		// RunContext and encodes it in the file suffix
		if let Some(middleware) = Middleware::from_class_in(&meta.context, &instance.class, Some(&mut properties)) {
			let new_path = {
				let mut paths = meta
					.context
					.sync_rules_of_type(&middleware, true)
					.iter()
					.filter_map(|rule| rule.locate(path, &instance.name, vfs.is_dir(path)))
					.collect::<Vec<PathBuf>>();

				paths.sort_by_key(|path| !path.exists());
				paths.first().map(|path| path.to_owned())
			};

			let file_path = if let Some(SourceEntry::File(path)) = meta.source.get_file_mut() {
				let mut current_path = path.to_owned();

				if let Some(new_path) = new_path {
					if current_path != new_path {
						vfs.rename(&current_path, &new_path)?;

						*path = new_path.clone();
						current_path = new_path;
					}
				}

				Some(current_path)
			} else {
				if let Some(new_path) = &new_path {
					meta.source.add_file(new_path);
				}

				new_path
			};

			if let Some(file_path) = file_path {
				let mut written = properties.clone();

				// A team file with CRLF line endings stays CRLF
				if rojo {
					if let Some(Variant::String(source)) = written.remove(&ustr("Source")) {
						let existing = std::fs::read(&file_path).ok();
						let source = rojo::match_line_endings(source, existing.as_deref());

						written.insert(ustr("Source"), Variant::String(source));
					}
				}

				let properties = middleware.write(written, &file_path, vfs)?;

				// Leftovers the file cannot carry go to the data sidecar in
				// every scope; `write_data` writes nothing for nothing
				if let Some(data_path) = locate_instance_data(&instance.name, path, meta, vfs) {
					if filter.matches_path(&data_path) {
						filter_warn!(instance.referent(), &data_path);
					} else if rojo {
						let data_path = rojo::write_meta(&data_path, &properties, vfs)?;
						meta.source.set_data(data_path)
					} else {
						let data_path = data::write_data(true, &instance.class, properties, &data_path, meta, vfs)?;
						meta.source.set_data(data_path)
					}
				}
			} else {
				error!("Failed to locate file for path {:?}", path.display());
			}
		} else if rojo {
			// No Rojo file form: nothing to write
		} else if let Some(data_path) = locate_instance_data(&instance.name, path, meta, vfs) {
			if filter.matches_path(&data_path) {
				filter_warn!(instance.referent(), &data_path);
			} else {
				let data_path = data::write_data(false, &instance.class, properties.clone(), &data_path, meta, vfs)?;
				meta.source.set_data(data_path)
			}
		}

		instance.properties = remembered.unwrap_or(properties);

		Ok(())
	}

	match meta.source.get().clone() {
		SourceKind::Path(mut path) => {
			if let Some(mut name) = snapshot.name {
				let original_name = meta.original_name.clone();

				if meta.context.scope().is_rojo() {
					if let Some(reason) = rojo::invalid_file_name(&name) {
						warn!(
							"Not renaming {} to {name} on disk: {reason}; Rojo scope never renames an instance to fit",
							instance.name
						);
						return Ok(());
					}
				} else if !verify_name(&mut name, &mut meta) {
					return Ok(());
				}

				path = rename_path(&path, &instance.name, &name);

				if !verify_path(&mut path, &mut name, &mut meta, vfs) {
					return Ok(());
				}

				*meta.source.get_mut() = SourceKind::Path(path.clone());

				let filter = meta.context.syncback_filter();

				if let Some(SourceEntry::Folder(path)) = meta.source.get_folder_mut() {
					let new_path = path.with_file_name(&name);

					if filter.matches_path(path) && filter.matches_path(&new_path) {
						filter_warn!(snapshot.id, path);
					} else {
						vfs.rename(path, &new_path)?;
						*path = new_path.clone();

						for mut entry in meta.source.relevant_mut() {
							match &mut entry {
								SourceEntry::File(path) | SourceEntry::Data(path) => {
									*path = new_path.join(path.get_name());
								}
								_ => continue,
							}
						}
					}
				} else {
					for mut entry in meta.source.relevant_mut() {
						match &mut entry {
							SourceEntry::File(path) | SourceEntry::Data(path) => {
								let new_path = rename_path(path, &instance.name, &name);

								if filter.matches_path(path) && filter.matches_path(&new_path) {
									filter_warn!(snapshot.id, path);
									continue;
								}

								vfs.rename(path, &new_path)?;
								*path = new_path;
							}
							_ => continue,
						}
					}
				}

				if original_name != meta.original_name && snapshot.properties.is_none() {
					if let Some(data_path) = locate_instance_data(&name, &path, &meta, vfs) {
						if filter.matches_path(&data_path) {
							filter_warn!(instance.referent(), &data_path);
						} else {
							write_original_name(&data_path, &meta, vfs)?;
						}
					}
				}

				instance.name = meta.original_name.clone().unwrap_or(name);
			}

			if let Some(properties) = snapshot.properties {
				update_non_project_properties(&path, properties, instance, &mut meta, vfs)?;
			}

			tree.update_meta(snapshot.id, meta);

			if let Some(_class) = snapshot.class {
				// You can't change the class of an instance inside Roblox Studio
				unreachable!()
			}

			if let Some(_meta) = snapshot.meta {
				// Currently Argon client does not update meta
				unreachable!()
			}
		}
		SourceKind::Project(_, _, node, _) if meta.context.scope().is_rojo() => {
			// The team's project file is never edited: a rename stays in
			// Studio, and only a `$path` node's script properties reach disk
			if snapshot.name.is_some() {
				warn!(
					"Not renaming {} on disk: it is declared in the project file, which Rojo scope never edits",
					instance.name
				);
			}

			if let (Some(properties), Some(custom_path)) = (snapshot.properties, &node.path) {
				let custom_path = meta
					.source
					.get()
					.path()
					.map(|project_path| project_path.with_file_name(custom_path.path()).clean())
					.unwrap();

				update_non_project_properties(&custom_path, properties, instance, &mut meta, vfs)?;
			}

			tree.update_meta(snapshot.id, meta);
		}
		SourceKind::Project(name, path, node, node_path) => {
			let mut project = Project::load(&path)?;

			if let Some(properties) = snapshot.properties {
				if let Some(custom_path) = node.path {
					let custom_path = path.with_file_name(custom_path.path()).clean();

					update_non_project_properties(&custom_path, properties, instance, &mut meta, vfs)?;

					let node = project
						.find_node_by_path(&node_path)
						.context(format!("Failed to find project node with path {node_path:?}"))?;

					node.properties = UstrMap::new();
					node.attributes = None;
					node.tags = Vec::new();
					node.keep_unknowns = None;
				} else {
					let node = project
						.find_node_by_path(&node_path)
						.context(format!("Failed to find project node with path {node_path:?}"))?;

					let class = node.class_name.unwrap_or(Ustr::from(&name));
					let properties = validate_properties(properties, meta.context.syncback_filter());

					node.properties = serialize_properties(&class, properties.clone());
					node.tags = Vec::new();
					node.keep_unknowns = None;

					instance.properties = properties;
				}
			}

			// It has to be done after updating properties as it may change the node path
			if let Some(new_name) = snapshot.name {
				let parent_node = project.find_node_by_path(&node_path.parent()).with_context(|| {
					format!("Failed to find parent project node with path {:?}", node_path.parent())
				})?;

				let node = parent_node
					.tree
					.remove(&name)
					.context(format!("Failed to remove project node with path {node_path:?}"))?;

				parent_node.tree.insert(new_name.clone(), node.clone());

				let node_path = node_path.parent().join(&new_name);

				*meta.source.get_mut() = SourceKind::Project(new_name.clone(), path.clone(), Box::new(node), node_path);

				instance.name = new_name;
			}

			tree.update_meta(snapshot.id, meta);
			project.save(&path)?;

			if let Some(_class) = snapshot.class {
				// You can't change the class of an instance inside Roblox Studio
				unreachable!()
			}

			if let Some(_meta) = snapshot.meta {
				// Currently Argon client does not update meta
				unreachable!()
			}
		}
		SourceKind::None => panic!("Attempted to update instance with no source: {:?}", snapshot.id),
	}

	Ok(())
}

pub fn apply_removal(id: Ref, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Removing {id:?}");

	let _breadcrumb = crash_handler::breadcrumb(format!(
		"applying the Studio removal of {id:?} ({})",
		tree.get_meta(id)
			.and_then(|meta| meta.source.get().path().map(|path| path.display().to_string()))
			.unwrap_or_else(|| "no source".into())
	));

	if let Some(instance) = tree.get_instance(id) {
		let filter = tree.get_meta(id).unwrap().context.syncback_filter();

		if filter.matches_name(&instance.name) || filter.matches_class(&instance.class) {
			filter_warn!(id);
			return Ok(());
		}
	} else {
		warn!("Attempted to remove instance that doesn't exist: {id:?}");
		return Ok(());
	}

	let meta = tree.get_meta(id).unwrap().clone();

	// Rojo scope deletes only folders, script files and their meta files.
	// An instance the project file declares, or one inside a model file, a
	// data module or a value, is deleted in Studio alone — the tree keeps it,
	// so the next connect restores it from disk exactly as Rojo would
	if meta.context.scope().is_rojo() {
		let declared = matches!(meta.source.get(), SourceKind::Project(..));

		if declared || !rojo::writable_source(&meta) {
			warn!(
				"Not deleting {} from disk: {} is not a folder or script file Rojo scope may remove",
				tree.get_instance(id)
					.map(|instance| instance.name.as_str())
					.unwrap_or("?"),
				describe_source(&meta)
			);
			return Ok(());
		}
	}

	fn remove_non_project_instances(id: Ref, meta: &Meta, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
		let filter = meta.context.syncback_filter();

		for entry in meta.source.relevant() {
			match entry {
				SourceEntry::Project(_) => continue,
				_ => {
					let path = entry.path();

					if vfs.exists(path) {
						if filter.matches_path(path) {
							filter_warn!(id, path);
						} else {
							vfs.remove(path)?
						}
					}
				}
			}
		}

		// Transform parent instance source from folder to file
		// if it no longer has any children. Rojo scope keeps the folder
		// form: `X/init.luau` is as valid to Rojo as `X.luau`, and renaming
		// it would only churn the team's history

		if meta.context.scope().is_rojo() {
			return Ok(());
		}

		let parent = tree
			.get_instance(id)
			.and_then(|instance| tree.get_instance(instance.parent()))
			.expect("Instance has no parent or parent does not have associated meta");

		if parent.children().len() != 1 {
			return Ok(());
		}

		let meta = tree.get_meta_mut(parent.referent()).unwrap();

		if let SourceKind::Path(folder_path) = meta.source.get().clone() {
			let name = folder_path.get_name();

			if let Some(file) = meta.source.get_file() {
				let init_path = file.path().to_owned();
				let file_path = meta
					.context
					.sync_rules()
					.iter()
					.find(|rule| rule.matches_child(&init_path))
					.and_then(|rule| rule.locate(&folder_path, name, false));

				if let Some(new_path) = file_path {
					let mut source = Source::file(&new_path);
					let mut moves = vec![(init_path.clone(), new_path.clone())];

					if let Some(data) = meta.source.get_data() {
						let data_path = meta
							.context
							.sync_rules_of_type(&Middleware::InstanceData, true)
							.iter()
							.find_map(|rule| rule.locate(&folder_path, name, false));

						if let Some(new_data) = data_path {
							moves.push((data.path().to_owned(), new_data.clone()));
							source.add_data(&new_data);
						}
					}

					let moving: Vec<&Path> = moves.iter().map(|(from, _)| from.as_path()).collect();
					let reshape = Reshape::to_flat(&folder_path, &new_path, moves.clone(), vfs)?;

					// The folder goes with the reshape, so it only demotes when
					// it holds nothing but the moving files (an unprojected or
					// ignored file would be deleted with it), and only into free
					// names; otherwise the folder form stays, which is valid
					if !reshape::holds_only(&folder_path, &moving, vfs)? {
						debug!(
							"Keeping the folder form of {}: it holds other files",
							folder_path.display()
						);
					} else if let Some(taken) = reshape.targets().into_iter().find(|target| vfs.exists(target)) {
						warn!(
							"Keeping the folder form of {}: {} already exists",
							folder_path.display(),
							taken.display()
						);
					} else {
						// Script and sidecar move as one crash-safe transaction
						reshape.run(vfs)?;
						meta.set_source(source);
					}
				}
			}
		}

		Ok(())
	}

	match meta.source.get() {
		SourceKind::Path(_) => remove_non_project_instances(id, &meta, tree, vfs)?,
		SourceKind::Project(name, path, node, node_path) => {
			let mut project = Project::load(path)?;
			let parent_node = project.find_node_by_path(&node_path.parent());

			parent_node.and_then(|node| node.tree.remove(name)).ok_or(anyhow!(
				"Failed to remove instance {:?} from project: {:?}",
				id,
				project
			))?;

			if node.path.is_some() {
				remove_non_project_instances(id, &meta, tree, vfs)?;
			}

			project.save(path)?;
		}
		SourceKind::None => error!("Attempted to remove instance with no source: {id:?}"),
	}

	tree.remove_instance(id);

	Ok(())
}
