use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
};

use log::{error, trace};
use rbx_dom_weak::types::Ref;

use crate::{
	core::{
		changes::Changes,
		conflict::{self, Captured},
		meta::{Context, SourceEntry, SourceKind},
		snapshot::{Snapshot, UpdatedSnapshot},
		tree::Tree,
	},
	ext::PathExt,
	middleware::{layout, new_snapshot, project::new_snapshot_node},
	stats, util,
	vfs::Vfs,
};

/// Safe only while resolving an *untracked* child directly beneath a
/// tracked directory. A newly created directory or an event under a new
/// ancestor still needs the normal recursive read. A delete of an already
/// absent, unprojectable name (an editor's temporary file after rename)
/// cannot remove a tracked child, which would have its own path entry.
pub(super) fn unrelated_file(tree: &Tree, vfs: &Vfs, path: &Path, ancestor: &Path, ids: &[Ref], deleted: bool) -> bool {
	if path.parent() != Some(ancestor) || crate::middleware::layout::is_staging(path) {
		return false;
	}
	let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
		return false;
	};
	ids.iter().all(|&id| {
		let Some(meta) = tree.get_meta(id) else { return false };
		if matches!(meta.source.get(), SourceKind::Project(_, _, node, _) if !node.tree.is_empty()) {
			return false;
		}
		meta.source
			.relevant()
			.iter()
			.any(|source| matches!(source, SourceEntry::Folder(dir) if dir == ancestor))
			&& !meta.context.may_project_file(name)
	}) && (vfs.is_file(path) || (deleted && !vfs.exists(path)))
}

/// Events already queued before a read can refer to the same tracked
/// ancestor (e.g. a burst of temporary files in one directory). Remember
/// successful, unchanged reads only for that fixed prefix of the channel.
/// A later arrival always starts a fresh window, even on an idle tree.
#[derive(Default)]
pub(super) struct ReadBatch {
	remaining: usize,
	generation: u64,
	clean: HashSet<Ref>,
	/// Built only for a burst of new files in a wide directory.
	siblings: Option<Siblings>,
}

struct Siblings {
	parent: Ref,
	generation: u64,
	names: HashSet<String>,
}

impl ReadBatch {
	pub(super) fn begin_event(&mut self, queued: usize) {
		if self.remaining == 0 {
			self.clean.clear();
			self.siblings = None;
			self.remaining = queued;
		} else {
			self.remaining -= 1;
		}
	}

	/// A new direct script with a fresh name cannot affect its siblings.
	/// Read it with the same scope, sidecar and shadowing rules as a normal
	/// snapshot. Anything that could take over an existing ref or define the
	/// folder itself falls back to the full sibling reconciliation.
	pub(super) fn add_script(&mut self, path: &Path, ids: &[Ref], tree: &mut Tree, vfs: &Vfs) -> Option<Changes> {
		let &[parent] = ids else { return None };
		// Let a mass import share the folder diff and its packed frames.
		// Avoid turning thousands of new files into individual sends.
		if self.remaining >= crate::constants::WS_PLUGIN_QUEUE / 8
			|| !matches!(path.extension()?.to_str()?, "lua" | "luau")
			|| tree.get_ids(path).is_some()
		{
			return None;
		}

		let dir = path.parent()?;
		let meta = tree.get_meta(parent)?;
		if !meta.context.uses_builtin_rules()
			|| !meta
				.source
				.relevant()
				.iter()
				.any(|entry| matches!(entry, SourceEntry::Folder(p) if p == dir))
			|| matches!(meta.source.get(), SourceKind::Project(_, _, node, _) if !node.tree.is_empty())
			|| layout::init_candidate(path, &meta.context).is_some()
			|| !vfs.is_file(path)
		{
			return None;
		}

		let child = new_snapshot(path, &meta.context, vfs).ok()??;
		if !util::is_script(&child.class)
			|| !child.children.is_empty()
			|| child.meta.original_name.is_some()
			|| !matches!(child.meta.source.relevant().as_slice(), [SourceEntry::File(file)] if file == path)
			|| vfs.is_dir(&dir.join(&child.name))
		{
			return None;
		}

		let children = tree.get_instance(parent)?.children();
		if !self
			.siblings
			.as_ref()
			.is_some_and(|index| index.parent == parent && index.generation == tree.generation())
		{
			self.siblings = None;
			if self.remaining > 0 && children.len() >= 64 {
				let mut names = HashSet::with_capacity(children.len());
				for &id in children {
					names.insert(tree.get_instance(id)?.name.to_ascii_lowercase());
				}
				self.siblings = Some(Siblings {
					parent,
					generation: tree.generation(),
					names,
				});
			}
		}

		if let Some(index) = &mut self.siblings {
			if !index.names.insert(child.name.to_ascii_lowercase()) {
				return None;
			}
		} else {
			for &id in children {
				if tree.get_instance(id)?.name.eq_ignore_ascii_case(&child.name) {
					return None;
				}
			}
		}

		let mut changes = Changes::new();
		add_child(child, parent, &mut changes, tree);
		if let Some(index) = &mut self.siblings {
			index.generation = tree.generation();
		}
		Some(changes)
	}

	pub(super) fn read(
		&mut self,
		id: Ref,
		tree: &mut Tree,
		vfs: &Vfs,
		capture: Option<(&Path, &mut HashMap<Ref, Captured>)>,
	) -> Option<Changes> {
		if self.generation != tree.generation() {
			self.clean.clear();
			self.generation = tree.generation();
		}
		if self.clean.contains(&id) {
			return None;
		}

		let changes = process_changes_inner(
			id,
			tree,
			vfs,
			&mut capture.map(|(workspace, states)| Before { workspace, states }),
		)?;
		if self.remaining > 0 && changes.is_empty() && self.generation == tree.generation() {
			self.clean.insert(id);
		}
		Some(changes)
	}
}

/// The conflict gate consumes pre-images for content updates and removal
/// roots only. Capture those immediately before changing their meta or DOM.
/// A rename also changes every descendant's instance path, so preserve the
/// old subtree in that uncommon case, before descending into it.
struct Before<'a> {
	workspace: &'a Path,
	states: &'a mut HashMap<Ref, Captured>,
}

impl Before<'_> {
	fn record(&mut self, tree: &Tree, id: Ref, renamed: bool) {
		if renamed {
			for old in conflict::capture_subtree(tree, id, self.workspace) {
				self.states.entry(old.info.id).or_insert(old);
			}
		} else if let std::collections::hash_map::Entry::Vacant(slot) = self.states.entry(id) {
			if let Some(old) = conflict::capture_instance(tree, id, self.workspace) {
				slot.insert(old);
			}
		}
	}
}

pub fn process_changes(id: Ref, tree: &mut Tree, vfs: &Vfs) -> Option<Changes> {
	process_changes_inner(id, tree, vfs, &mut None)
}

fn process_changes_inner(id: Ref, tree: &mut Tree, vfs: &Vfs, before: &mut Option<Before<'_>>) -> Option<Changes> {
	trace!("Processing changes for instance: {id:?}");

	let mut changes = Changes::new();

	let meta = tree.get_meta(id)?;
	let source = meta.source.get();

	let process_path = |path: &Path| -> Option<Option<Snapshot>> {
		match new_snapshot(path, &meta.context, vfs) {
			Ok(snapshot) => Some(snapshot),
			Err(err) => {
				error!("Failed to process changes: {err}, source: {source:?}");
				None
			}
		}
	};

	let snapshot = match source {
		SourceKind::Project(name, path, node, node_path) => {
			if node_path.is_root() {
				process_path(path)?
			} else {
				let parent_class = tree
					.get_instance(id)
					.and_then(|instance| tree.get_instance(instance.parent()))
					.map(|parent| parent.class.to_string());

				match new_snapshot_node(
					name,
					path,
					*node.clone(),
					node_path.clone(),
					parent_class.as_deref(),
					&meta.context,
					vfs,
				) {
					Ok(snapshot) => Some(snapshot),
					Err(err) => {
						error!("Failed to process changes: {err}, source: {source:?}");
						return None;
					}
				}
			}
		}
		SourceKind::Path(path) => process_path(path)?,
		SourceKind::None => panic!(
			"Fatal processing error: `SourceKind::None` should not be present in the tree! Id: {id:?}, meta: {meta:#?}"
		),
	};

	// A source that is gone may have been renamed to a sibling that carries
	// the same instance under another class (`find_class_change`)
	let snapshot = snapshot.or_else(|| match source {
		SourceKind::Path(path) => {
			let name = &tree.get_instance(id)?.name;
			find_class_change(id, path, name, &meta.context, tree, vfs)
		}
		_ => None,
	});

	// Handle additions, modifications and child removals
	if let Some(snapshot) = snapshot {
		process_child_changes(id, snapshot, &mut changes, tree, before);
	// Handle regular removals
	} else {
		if let Some(before) = before {
			before.record(tree, id, false);
		}
		tree.remove_instance(id);
		changes.remove(id);
	}

	Some(changes)
}

fn process_child_changes(
	id: Ref,
	mut snapshot: Snapshot,
	changes: &mut Changes,
	tree: &mut Tree,
	before: &mut Option<Before<'_>>,
) {
	// Process instance changes
	let mut updated_snapshot = UpdatedSnapshot::new(id);

	// A mutable borrow advances the generation used by the sync-base
	// writer. Watcher echoes and unchanged rescans must stay read-only.
	let instance = tree.get_instance(id).unwrap();
	let name_changed = snapshot.name != instance.name;
	let class_changed = snapshot.class != instance.class;
	let properties_changed = snapshot.properties != instance.properties;

	if name_changed || class_changed || properties_changed {
		if let Some(before) = before {
			before.record(tree, id, name_changed);
		}
	}

	updated_snapshot.meta = if snapshot.meta != *tree.get_meta(id).expect("Instance meta not found") {
		tree.update_meta(id, snapshot.meta.clone());
		Some(snapshot.meta)
	} else {
		None
	};

	if name_changed || class_changed || properties_changed {
		let instance = tree.get_instance_mut(id).unwrap();
		if name_changed {
			instance.name.clone_from(&snapshot.name);
			updated_snapshot.name = Some(snapshot.name);
		}
		if class_changed {
			instance.class = snapshot.class;
			updated_snapshot.class = Some(snapshot.class);
		}
		if properties_changed {
			instance.properties.clone_from(&snapshot.properties);
			updated_snapshot.properties = Some(snapshot.properties);
		}
	}

	if !updated_snapshot.is_empty() {
		// Track `lines_synced` stat
		if let Some(properties) = &updated_snapshot.properties {
			let loc = util::count_loc_from_properties(properties);
			stats::lines_synced(loc as u32);
		}

		changes.update(updated_snapshot);
	}

	for removed in pair_children(tree, id, &mut snapshot.children) {
		if let Some(before) = before {
			before.record(tree, removed, false);
		}
		tree.remove_instance(removed);
		changes.remove(removed);
	}

	// Process child changes and find new children
	for child in snapshot.children {
		if child.id.is_some() {
			process_child_changes(child.id, child, changes, tree, before);
		} else {
			add_child(child, id, changes, tree);
		}
	}
}

fn add_child(mut child: Snapshot, parent: Ref, changes: &mut Changes, tree: &mut Tree) {
	insert_children(&mut child, parent, tree);
	stats::lines_synced(util::count_loc_from_properties(&child.properties) as u32);
	changes.add(child, parent);
}

/// Keep refs in sibling order, matching exact (name, class) pairs before
/// considering class changes. An unchanged directory needs no index at all.
fn pair_children(tree: &Tree, parent: Ref, children: &mut [Snapshot]) -> Vec<Ref> {
	let previous = tree.get_instance(parent).unwrap().children();
	if previous.len() == children.len()
		&& previous.iter().zip(children.iter()).all(|(&id, child)| {
			let old = tree.get_instance(id).unwrap();
			old.name == child.name && old.class == child.class
		}) {
		for (&id, child) in previous.iter().zip(children) {
			child.set_id(id);
		}
		return Vec::new();
	}

	// Index in reverse so pop() always takes the first remaining sibling,
	// including duplicate names. Borrow the names until both passes finish.
	let mut exact = HashMap::with_capacity(children.len());
	for (index, child) in children.iter().enumerate().rev() {
		exact
			.entry((child.name.as_str(), child.class))
			.or_insert_with(Vec::new)
			.push(index);
	}
	let mut matched = vec![Ref::none(); children.len()];
	let mut unpaired = Vec::new();
	for &id in previous {
		let old = tree.get_instance(id).unwrap();
		if let Some(index) = exact.get_mut(&(old.name.as_str(), old.class)).and_then(Vec::pop) {
			matched[index] = id;
		} else {
			unpaired.push(id);
		}
	}

	// A folder gaining init.luau or a renamed script suffix keeps its ref.
	if !unpaired.is_empty() {
		let mut remaining = HashMap::new();
		for (index, child) in children.iter().enumerate().rev() {
			if matched[index].is_none() {
				remaining
					.entry(child.name.as_str())
					.or_insert_with(Vec::new)
					.push(index);
			}
		}
		unpaired.retain(|&id| {
			let name = tree.get_instance(id).unwrap().name.as_str();
			if let Some(index) = remaining.get_mut(name).and_then(Vec::pop) {
				matched[index] = id;
				false
			} else {
				true
			}
		});
	}

	for (child, id) in children.iter_mut().zip(matched) {
		if id.is_some() {
			child.set_id(id);
		}
	}
	unpaired
}

/// A built-in flat file is the instance name plus a literal suffix.
/// Probe those names and the folder form in a wide directory. The number
/// of probes is independent of the sibling count. Fall back to readdir
/// when templates, spelling, or competing forms need the original order.
fn replacement_paths(
	id: Ref,
	old: &Path,
	name: &str,
	context: &Context,
	tree: &Tree,
	vfs: &Vfs,
) -> Option<Vec<PathBuf>> {
	let parent = old.parent()?;
	if !context.uses_builtin_rules()
		|| Path::new(name).file_name()? != name
		|| tree.get_instance(tree.get_instance(id)?.parent())?.children().len() < 64
	{
		return None;
	}

	let mut found = None;
	let mut check = |path: PathBuf| -> Option<()> {
		if path == old || found.as_ref() == Some(&path) || !vfs.exists(&path) || tree.get_ids(&path).is_some() {
			return Some(());
		}
		// A synthesized spelling can hit a different name on a
		// case-insensitive volume. Re-list symlinks and aliases too.
		if found.is_some() || std::fs::canonicalize(&path).ok()? != path {
			return None;
		}
		found = Some(path);
		Some(())
	};
	check(parent.join(name))?;
	for rule in context.sync_rules() {
		if rule.middleware == crate::middleware::Middleware::InstanceData {
			continue;
		}
		let Some(pattern) = &rule.pattern else { continue };
		let suffix = pattern.as_str().strip_prefix('*')?;
		if !suffix.starts_with('.') || suffix.contains(['*', '?', '[', '/', '\\']) {
			return None;
		}
		// A rule without an explicit suffix uses file_stem, which removes
		// just the final extension (including for *.project.json).
		let suffix = match rule.suffix.as_deref() {
			Some(explicit) if explicit == suffix => explicit,
			Some(_) => return None,
			None => &suffix[suffix.rfind('.')?..],
		};
		check(parent.join(format!("{name}{suffix}")))?;
	}
	Some(found.into_iter().collect())
}

/// The instance whose source is gone may not be gone at all. A rename that
/// changes a script's suffix (`X.server.luau` → `X.luau`) reaches the
/// processor as the old path's deletion and the new path's creation, and the
/// deletion is usually processed first — read on its own, that is a removal
/// followed by an unrelated addition: a new ref, the Studio-side children of
/// the old instance lost, and a duplicate left beside the new one whenever
/// the removal is held back while the addition goes through. When a sibling
/// that nothing in the tree claims yet now resolves to the same instance
/// name, the instance changed class instead: its snapshot, processed against
/// the same ref, becomes one class-change update.
///
/// Names are resolved from the sync rules before any candidate is read.
fn find_class_change(id: Ref, path: &Path, name: &str, context: &Context, tree: &Tree, vfs: &Vfs) -> Option<Snapshot> {
	let parent = path.parent()?;
	let entries = replacement_paths(id, path, name, context, tree, vfs).or_else(|| vfs.read_dir(parent).ok())?;

	for entry in entries {
		if context.uses_builtin_rules() && !entry.get_name().starts_with(name) {
			continue;
		}
		if entry == path || tree.get_ids(&entry).is_some() {
			continue;
		}

		let candidate = if vfs.is_dir(&entry) {
			Some(entry.get_name().to_owned())
		} else {
			context
				.sync_rules()
				.iter()
				.find_map(|rule| rule.resolve(&entry))
				.map(|resolved| resolved.name)
		};

		if candidate.as_deref() != Some(name) {
			continue;
		}

		match new_snapshot(&entry, context, vfs) {
			Ok(Some(snapshot)) if snapshot.name == name => {
				trace!(
					"{} replaces {}: same instance, new class",
					entry.display(),
					path.display()
				);
				return Some(snapshot);
			}
			Ok(_) => {}
			Err(err) => error!("Failed to read a possible replacement of {}: {err}", path.display()),
		}
	}

	None
}

fn insert_children(snapshot: &mut Snapshot, parent: Ref, tree: &mut Tree) {
	// The tree takes only this node. Cloning the descendants here used
	// to copy every script once for each ancestor in a new subtree.
	let children = std::mem::take(&mut snapshot.children);
	let id = tree.insert_instance(snapshot.clone(), parent);
	snapshot.children = children;

	snapshot.set_id(id);

	for child in snapshot.children.iter_mut() {
		insert_children(child, id, tree);
	}
}

#[cfg(test)]
mod tests {
	//! A class change on disk — a directory gaining or losing `init.luau`, a
	//! script renamed to another suffix — must reach Studio as one update
	//! that keeps the instance's ref, never as an addition beside a removal
	//! (which leaves a duplicate in Studio whenever the removal does not land).
	//! Each test drives `process_changes` the way the processor's VFS handler
	//! does: the event path resolves to the nearest tracked ancestor-or-self.

	use super::*;
	use crate::{core::meta::Meta, project::Project};
	use std::{fs, path::PathBuf};

	struct Fixture {
		_dir: tempfile::TempDir,
		src: PathBuf,
		tree: Tree,
		vfs: Vfs,
	}

	impl Fixture {
		/// A full-scope place project with `src/` synced as ServerScriptService
		fn new(files: &[(&str, &str)]) -> Self {
			let dir = tempfile::tempdir().unwrap();
			let root = dir.path().canonicalize().unwrap();

			for (path, contents) in files {
				let path = root.join("src").join(path);
				fs::create_dir_all(path.parent().unwrap()).unwrap();
				fs::write(path, contents).unwrap();
			}

			fs::write(
				root.join("default.project.json"),
				r#"{"name":"fixture","tree":{"$className":"DataModel","ServerScriptService":{"$path":"src"}},"scope":"full"}"#,
			)
			.unwrap();

			let project = Project::load(&root.join("default.project.json")).unwrap();
			let vfs = Vfs::new(false);
			let meta = Meta::from_project(&project);
			let snapshot = new_snapshot(&project.path, &meta.context, &vfs).unwrap().unwrap();

			Self {
				_dir: dir,
				src: root.join("src"),
				tree: Tree::new(snapshot),
				vfs,
			}
		}

		fn path(&self, relative: &str) -> PathBuf {
			self.src.join(relative)
		}

		/// What the VFS handler does with an event at `relative`
		fn event(&mut self, relative: &str) -> Changes {
			let path = self.path(relative);
			let mut current = path.as_path();

			let ids = loop {
				if let Some(ids) = self.tree.get_ids(current) {
					break ids.to_owned();
				}

				current = current.parent().expect("no tracked ancestor");
			};

			let mut changes = Changes::new();

			for id in ids {
				if let Some(processed) = process_changes(id, &mut self.tree, &self.vfs) {
					changes.extend(processed);
				}
			}

			changes
		}

		/// The ref of the instance at `ServerScriptService/<name>`
		fn child(&self, name: &str) -> Ref {
			self.child_of(self.service(), name)
		}

		fn child_of(&self, parent: Ref, name: &str) -> Ref {
			let parent = self.tree.get_instance(parent).unwrap();

			*parent
				.children()
				.iter()
				.find(|child| self.tree.get_instance(**child).unwrap().name == name)
				.unwrap_or_else(|| panic!("no child {name}"))
		}

		fn service(&self) -> Ref {
			*self.tree.get_ids(&self.src).unwrap().first().unwrap()
		}

		fn class_of(&self, id: Ref) -> String {
			self.tree.get_instance(id).unwrap().class.to_string()
		}

		fn count_named(&self, name: &str) -> usize {
			let service = self.tree.get_instance(self.service()).unwrap();

			service
				.children()
				.iter()
				.filter(|child| self.tree.get_instance(**child).unwrap().name == name)
				.count()
		}
	}

	#[test]
	fn only_unmapped_regular_files_directly_in_known_folders_can_skip_a_scan() {
		let fixture = Fixture::new(&[("A.luau", "return 1")]);
		let ids = fixture.tree.get_ids(&fixture.src).unwrap();
		let skip = |path: &str| {
			unrelated_file(
				&fixture.tree,
				&fixture.vfs,
				&fixture.path(path),
				&fixture.src,
				ids,
				false,
			)
		};
		for name in [
			"edit.tmp",
			"B.luau",
			"A.meta.json",
			"A.data.json",
			"init.meta.json",
			"init.server.luau",
			"B.LUAU",
			"x.project.json",
		] {
			fs::write(fixture.path(name), "").unwrap();
			assert_eq!(skip(name), name == "edit.tmp", "{name}");
		}
		fs::create_dir(fixture.path("folder.tmp")).unwrap();
		fs::write(fixture.path("folder.tmp/nested.tmp"), "").unwrap();
		assert!(!skip("folder.tmp"));
		assert!(!skip("folder.tmp/nested.tmp"));
		assert!(!skip("gone.tmp"));
		let deleted = |path: &str| {
			unrelated_file(
				&fixture.tree,
				&fixture.vfs,
				&fixture.path(path),
				&fixture.src,
				ids,
				true,
			)
		};
		assert!(deleted(".edit.tmp"));
		assert!(!deleted("folder.tmp"));
		assert!(!deleted("gone.meta.json"));
		assert!(!deleted("gone.luau"));
		assert!(!deleted("absent/.scratch.tmp"));

		let mut project = Project::load(&fixture.src.parent().unwrap().join("default.project.json")).unwrap();
		project
			.sync_rules
			.push(crate::core::meta::SyncRule::new(crate::middleware::Middleware::ModuleScript).with_pattern("*.tmp"));
		assert!(Meta::from_project(&project).context.may_project_file("edit.tmp"));
	}

	#[test]
	fn a_fresh_script_matches_the_full_projection_without_reading_its_siblings() {
		let names = (0..80).map(|index| format!("Item{index}.luau")).collect::<Vec<_>>();
		let files = names.iter().map(|name| (name.as_str(), "return 1")).collect::<Vec<_>>();
		let mut fixture = Fixture::new(&files);
		let parent = fixture.service();
		let old = fixture.child("Item1");
		let mut batch = ReadBatch::default();
		for script in ["Alpha.luau", "New.Name.server.lua", "Other.client.luau"] {
			let path = fixture.path(script);
			fs::write(&path, "return 5").unwrap();
			batch.begin_event(3);
			let added = batch
				.add_script(&path, &[parent], &mut fixture.tree, &fixture.vfs)
				.unwrap();
			assert_eq!(added.total(), 1);
			let addition = &added.additions[0];
			assert_eq!(addition.parent, parent);
			assert_eq!(fixture.tree.get_ids(&path).unwrap(), &[addition.id]);
			assert_eq!(fixture.child(&addition.name), addition.id);
			assert!(batch
				.add_script(&path, &[parent], &mut fixture.tree, &fixture.vfs)
				.is_none());
		}
		assert_eq!(fixture.child("Item1"), old);
		assert!(process_changes(parent, &mut fixture.tree, &fixture.vfs)
			.unwrap()
			.is_empty());

		// A different mutation while a batch is open invalidates the name index.
		fs::write(fixture.path("Later.luau"), "return 6").unwrap();
		let later = fixture.event("Later.luau").additions[0].id;
		let path = fixture.path("Later.server.luau");
		fs::rename(fixture.path("Later.luau"), &path).unwrap();
		assert!(batch
			.add_script(&path, &[parent], &mut fixture.tree, &fixture.vfs)
			.is_none());
		assert_class_change(&fixture.event("Later.server.luau"), later, "Script");
	}

	#[test]
	fn script_fast_path_leaves_ambiguous_or_indirect_events_for_reconciliation() {
		let mut fixture = Fixture::new(&[("Taken.luau", "return 1"), ("Folder/Child.luau", "return 2")]);
		let parent = fixture.service();
		let mut batch = ReadBatch::default();
		let generation = fixture.tree.generation();
		fs::write(fixture.path("Extra.meta.json"), r#"{"originalName":"Alias"}"#).unwrap();
		fs::create_dir(fixture.path("Fresh")).unwrap();
		for file in [
			"Taken.server.luau",
			"TAKEN.client.lua",
			"Folder.luau",
			"Folder/Nested.luau",
			"init.server.lua",
			"Extra.luau",
			"Other.json",
			"Fresh.luau",
		] {
			let path = fixture.path(file);
			fs::write(&path, "return 1").unwrap();
			assert!(
				batch
					.add_script(&path, &[parent], &mut fixture.tree, &fixture.vfs)
					.is_none(),
				"{file}"
			);
		}
		let path = fixture.path("New.luau");
		fs::write(&path, "return 2").unwrap();
		assert!(batch
			.add_script(&path, &[parent, parent], &mut fixture.tree, &fixture.vfs)
			.is_none());
		batch.begin_event(crate::constants::WS_PLUGIN_QUEUE);
		assert!(batch
			.add_script(&path, &[parent], &mut fixture.tree, &fixture.vfs)
			.is_none());
		assert_eq!(fixture.tree.generation(), generation);
	}

	#[test]
	fn a_clean_read_only_covers_events_already_waiting_for_the_same_tree() {
		let mut fixture = Fixture::new(&[("A.luau", "return 1")]);
		let service = fixture.service();
		let mut batch = ReadBatch::default();
		batch.begin_event(2);
		assert!(batch
			.read(service, &mut fixture.tree, &fixture.vfs, None)
			.unwrap()
			.is_empty());
		batch.begin_event(2); // another event arrived after the first read
		assert!(batch.read(service, &mut fixture.tree, &fixture.vfs, None).is_none());
		batch.begin_event(1);
		assert!(batch.read(service, &mut fixture.tree, &fixture.vfs, None).is_none());

		fs::write(fixture.path("A.luau"), "return 2").unwrap();
		batch.begin_event(2);
		let changed = batch.read(service, &mut fixture.tree, &fixture.vfs, None).unwrap();
		assert_eq!(changed.updates.len(), 1);
		batch.begin_event(1);
		assert!(batch
			.read(service, &mut fixture.tree, &fixture.vfs, None)
			.unwrap()
			.is_empty());
		// A concurrent Studio write or bulk apply invalidates the clean read.
		let script = fixture.child("A");
		fixture.tree.get_instance_mut(script).unwrap().properties.clear();
		batch.begin_event(0);
		let repaired = batch.read(service, &mut fixture.tree, &fixture.vfs, None).unwrap();
		assert_eq!(repaired.updates[0].id, script);
	}

	#[test]
	fn conflicts_capture_only_changed_content_and_removal_roots_before_mutation() {
		let mut fixture = Fixture::new(&[
			("A.luau", "return 1"),
			("B.luau", "return 2"),
			("Nested/C.luau", "return 3"),
		]);
		let service = fixture.service();
		let a = fixture.child("A");
		let folder = fixture.child("Nested");
		let workspace = fixture.src.parent().unwrap();
		let mut batch = ReadBatch::default();
		let mut states = HashMap::new();
		batch
			.read(service, &mut fixture.tree, &fixture.vfs, Some((workspace, &mut states)))
			.unwrap();
		assert!(states.is_empty());
		fs::write(fixture.path("A.luau"), "return 4").unwrap();
		fs::remove_dir_all(fixture.path("Nested")).unwrap();
		let changes = batch
			.read(service, &mut fixture.tree, &fixture.vfs, Some((workspace, &mut states)))
			.unwrap();
		assert_eq!(changes.updates[0].id, a);
		assert_eq!(changes.removals, vec![folder]);
		assert_eq!(states.len(), 2);
		assert_eq!(states[&a].content.source().as_deref(), Some("return 1"));
		assert_eq!(states[&folder].info.instance_path, "ServerScriptService/Nested");
		assert!(fixture.tree.get_instance(folder).is_none());
	}

	#[test]
	fn a_failed_read_is_retried_even_within_a_batch() {
		let mut fixture = Fixture::new(&[("A.luau", "return 1")]);
		let script = fixture.child("A");
		let mut batch = ReadBatch::default();
		fs::write(fixture.path("A.luau"), [0xff]).unwrap();
		batch.begin_event(1);
		assert!(batch.read(script, &mut fixture.tree, &fixture.vfs, None).is_none());
		fs::write(fixture.path("A.luau"), "return 2").unwrap();
		batch.begin_event(0);
		let changes = batch.read(script, &mut fixture.tree, &fixture.vfs, None).unwrap();
		assert_eq!(changes.updates[0].id, script);
	}

	#[test]
	fn unchanged_rescans_leave_the_sync_base_clean() {
		let mut fixture = Fixture::new(&[("A.luau", "return 1"), ("Nested/B.luau", "return 2")]);
		let generation = fixture.tree.generation();
		let service = fixture.service();
		assert!(process_changes(service, &mut fixture.tree, &fixture.vfs)
			.unwrap()
			.is_empty());
		assert_eq!(fixture.tree.generation(), generation);

		fs::write(fixture.path("Nested/B.luau"), "return 3").unwrap();
		let changes = process_changes(service, &mut fixture.tree, &fixture.vfs).unwrap();
		assert_eq!(changes.updates.len(), 1);
		assert!(fixture.tree.generation() > generation);
	}

	#[test]
	fn duplicate_names_keep_exact_matches_before_class_changes() {
		let item = |class: &str| Snapshot::new().with_name("X").with_class(class);
		let tree = Tree::new(Snapshot::new().with_children(vec![
			item("Folder"),
			item("Script"),
			item("Script"),
			item("LocalScript"),
		]));
		let old = tree.root().children();
		let mut next = [item("Script"), item("ModuleScript"), item("Script")];
		assert_eq!(pair_children(&tree, tree.root_ref(), &mut next), vec![old[3]]);
		assert_eq!(next.map(|child| child.id), [old[1], old[0], old[2]]);
	}

	/// Exactly one update — a class change to `class` on `id` — and nothing else
	fn assert_class_change(changes: &Changes, id: Ref, class: &str) {
		assert!(
			changes.additions.is_empty() && changes.removals.is_empty(),
			"a class change must not be an addition/removal pair: {changes:#?}"
		);
		assert_eq!(changes.updates.len(), 1, "{changes:#?}");
		assert_eq!(changes.updates[0].id, id, "the update keeps the instance's ref");
		assert_eq!(changes.updates[0].class.as_deref(), Some(class));
	}

	#[test]
	fn a_directory_gaining_and_losing_init_luau_is_one_class_change() {
		let mut fixture = Fixture::new(&[("Tests/A.luau", "return 1"), ("Tests/Sub/B.server.luau", "print(1)")]);
		let tests = fixture.child("Tests");
		let a = fixture.child_of(tests, "A");
		let sub = fixture.child_of(tests, "Sub");

		fs::write(fixture.path("Tests/init.luau"), "return {}").unwrap();
		let changes = fixture.event("Tests/init.luau");

		assert_class_change(&changes, tests, "ModuleScript");
		assert_eq!(fixture.class_of(tests), "ModuleScript");
		assert_eq!(fixture.child_of(tests, "A"), a, "children keep their refs");
		assert_eq!(fixture.child_of(tests, "Sub"), sub);

		fs::remove_file(fixture.path("Tests/init.luau")).unwrap();
		let changes = fixture.event("Tests/init.luau");

		assert_class_change(&changes, tests, "Folder");
		assert_eq!(fixture.count_named("Tests"), 1);
	}

	#[test]
	fn renaming_init_server_luau_to_init_luau_is_one_class_change() {
		let mut fixture = Fixture::new(&[("Tests/init.server.luau", "print(0)"), ("Tests/A.luau", "return 1")]);
		let tests = fixture.child("Tests");

		assert_eq!(fixture.class_of(tests), "Script");

		fs::rename(fixture.path("Tests/init.server.luau"), fixture.path("Tests/init.luau")).unwrap();

		let deleted = fixture.event("Tests/init.server.luau");
		let created = fixture.event("Tests/init.luau");

		assert_class_change(&deleted, tests, "ModuleScript");
		assert!(
			created.is_empty(),
			"the second half of the rename is already applied: {created:#?}"
		);

		fs::rename(fixture.path("Tests/init.luau"), fixture.path("Tests/init.server.luau")).unwrap();

		let deleted = fixture.event("Tests/init.luau");
		let created = fixture.event("Tests/init.server.luau");

		assert_class_change(&deleted, tests, "Script");
		assert!(created.is_empty(), "{created:#?}");
	}

	#[test]
	fn wide_directory_replacements_keep_dotted_names_and_detect_ambiguity() {
		let names = (0..100).map(|index| format!("Item.{index}.luau")).collect::<Vec<_>>();
		let files = names.iter().map(|name| (name.as_str(), "return 1")).collect::<Vec<_>>();
		let mut fixture = Fixture::new(&files);
		let first = fixture.child("Item.1");
		let next = fixture.child("Item.2");
		let gone = fixture.child("Item.3");
		let old = fixture.path(&names[1]);
		let new = fixture.path("Item.1.server.lua");
		fs::rename(&old, &new).unwrap();
		let context = fixture.tree.get_meta(first).unwrap().context.clone();
		let paths = |name: &str| replacement_paths(first, &old, name, &context, &fixture.tree, &fixture.vfs);
		assert!(paths("../Item.1").is_none());
		let competitor = fixture.path("Item.1.local.luau");
		fs::write(&competitor, "print(2)").unwrap();
		assert!(paths("Item.1").is_none(), "ambiguous forms need directory order");
		fs::remove_file(&competitor).unwrap();
		assert_class_change(&fixture.event(&names[1]), first, "Script");
		assert!(fixture.event("Item.1.server.lua").is_empty());
		assert_eq!(fixture.child("Item.1"), first);

		fs::remove_file(fixture.path(&names[2])).unwrap();
		fs::create_dir(fixture.path("Item.2")).unwrap();
		assert_class_change(&fixture.event(&names[2]), next, "Folder");
		fs::remove_file(fixture.path(&names[3])).unwrap();
		assert_eq!(fixture.event(&names[3]).removals, vec![gone]);
		assert!(fixture.tree.exists(fixture.child("Item.30")));
	}

	#[test]
	fn a_flat_suffix_rename_is_one_class_change_whichever_event_comes_first() {
		let mut fixture = Fixture::new(&[("X.server.luau", "print('x')")]);
		let x = fixture.child("X");

		// The deletion first — the usual order for a rename
		fs::rename(fixture.path("X.server.luau"), fixture.path("X.luau")).unwrap();

		let deleted = fixture.event("X.server.luau");
		let created = fixture.event("X.luau");

		assert_class_change(&deleted, x, "ModuleScript");
		assert!(created.is_empty(), "{created:#?}");
		assert_eq!(fixture.count_named("X"), 1);

		// The creation first: it lands on the parent directory, which must
		// pair the renamed file with the instance by name
		fs::rename(fixture.path("X.luau"), fixture.path("X.server.luau")).unwrap();

		let created = fixture.event("X.server.luau");
		let deleted = fixture.event("X.luau");

		assert_class_change(&created, x, "Script");
		assert!(deleted.is_empty(), "{deleted:#?}");
		assert_eq!(fixture.count_named("X"), 1);
	}

	#[test]
	fn a_class_change_seen_from_the_parent_directory_keeps_the_ref() {
		let mut fixture = Fixture::new(&[("Tests/A.luau", "return 1")]);
		let tests = fixture.child("Tests");
		let a = fixture.child_of(tests, "A");

		fs::write(fixture.path("Tests/init.luau"), "return {}").unwrap();

		// An event on the service directory itself (a coalesced or
		// directory-level watcher event) re-reads the whole directory
		let service = fixture.service();
		let changes = process_changes(service, &mut fixture.tree, &fixture.vfs).unwrap();

		assert_class_change(&changes, tests, "ModuleScript");
		assert_eq!(fixture.child_of(tests, "A"), a);
		assert_eq!(fixture.count_named("Tests"), 1);
	}

	#[test]
	fn a_real_deletion_is_still_a_removal() {
		let mut fixture = Fixture::new(&[("X.server.luau", "print('x')"), ("Y.luau", "return 1")]);
		let x = fixture.child("X");

		// An unrelated new sibling is not a replacement
		fs::write(fixture.path("Z.luau"), "return 2").unwrap();
		fs::remove_file(fixture.path("X.server.luau")).unwrap();

		let changes = fixture.event("X.server.luau");

		assert!(
			changes.additions.is_empty() && changes.updates.is_empty(),
			"{changes:#?}"
		);
		assert_eq!(changes.removals, vec![x]);
		assert!(!fixture.tree.exists(x));
	}

	#[test]
	fn a_same_named_sibling_next_to_the_original_is_an_addition() {
		let mut fixture = Fixture::new(&[("X.server.luau", "print('x')")]);
		let x = fixture.child("X");

		// Both files exist: two instances named X, the original untouched
		fs::write(fixture.path("X.luau"), "return 'x'").unwrap();

		let changes = fixture.event("X.luau");

		assert!(
			changes.removals.is_empty() && changes.updates.is_empty(),
			"{changes:#?}"
		);
		assert_eq!(changes.additions.len(), 1);
		assert_eq!(changes.additions[0].class, "ModuleScript");
		assert_eq!(fixture.class_of(x), "Script");
		assert_eq!(fixture.count_named("X"), 2);
	}
}
