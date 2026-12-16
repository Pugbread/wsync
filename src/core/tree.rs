use log::error;
use multimap::MultiMap;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, Instance, InstanceBuilder, WeakDom,
};
use sha2::{Digest, Sha256};
use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::Mutex,
};

use super::{meta::Meta, snapshot::Snapshot};

/// The comparison digest folds CRLF but preserves a lone carriage return.
/// Bulk transfers have a separate, raw-byte manifest.
pub fn source_hash(source: &str) -> String {
	let digest = if source.contains('\r') {
		Sha256::digest(source.replace("\r\n", "\n").as_bytes())
	} else {
		Sha256::digest(source.as_bytes())
	};
	format!("{digest:x}")
}

#[derive(Debug)]
pub struct Tree {
	dom: WeakDom,
	path_to_ids: MultiMap<PathBuf, Ref>,
	id_to_meta: HashMap<Ref, Meta>,
	/// Lazy, one digest per live script. Only get_instance_mut exposes
	/// mutable DOM contents. It invalidates before returning the borrow.
	source_hashes: Mutex<HashMap<Ref, String>>,
	/// Bumped on every mutable access. Nothing interprets the value; it only
	/// answers "has anything changed since I last looked" for the sync base
	/// writer, which would otherwise rehash the whole tree on every tick
	generation: u64,
}

impl Tree {
	pub fn new(snapshot: Snapshot) -> Self {
		let builder = InstanceBuilder::new(snapshot.class)
			.with_name(snapshot.name)
			.with_properties(snapshot.properties);

		let mut tree = Self {
			dom: WeakDom::new(builder),
			id_to_meta: HashMap::new(),
			source_hashes: Mutex::new(HashMap::new()),
			path_to_ids: MultiMap::new(),
			generation: 0,
		};

		let root_ref = tree.dom.root_ref();

		tree.insert_meta(root_ref, snapshot.meta);

		for child in snapshot.children {
			tree.insert_instance_recursive(child, root_ref);
		}

		tree
	}

	pub fn insert_instance(&mut self, snapshot: Snapshot, parent: Ref) -> Ref {
		self.generation += 1;

		let builder = InstanceBuilder::new(snapshot.class)
			.with_name(snapshot.meta.original_name.as_ref().unwrap_or(&snapshot.name))
			.with_properties(snapshot.properties);

		let id = self.dom.insert(parent, builder);

		self.insert_meta(id, snapshot.meta);

		id
	}

	pub fn insert_instance_recursive(&mut self, snapshot: Snapshot, parent: Ref) -> Ref {
		self.generation += 1;

		let builder = InstanceBuilder::new(snapshot.class)
			.with_name(snapshot.meta.original_name.as_ref().unwrap_or(&snapshot.name))
			.with_properties(snapshot.properties);

		let id = self.dom.insert(parent, builder);

		self.insert_meta(id, snapshot.meta);

		for child in snapshot.children {
			self.insert_instance_recursive(child, id);
		}

		id
	}

	pub fn insert_instance_with_ref(&mut self, snapshot: Snapshot, parent: Ref) {
		self.generation += 1;

		let builder = InstanceBuilder::new(snapshot.class)
			.with_name(snapshot.meta.original_name.as_ref().unwrap_or(&snapshot.name))
			.with_referent(snapshot.id)
			.with_properties(snapshot.properties);

		let id = self.dom.insert(parent, builder);

		self.insert_meta(id, snapshot.meta);
	}

	pub fn remove_instance(&mut self, id: Ref) {
		self.generation += 1;

		if id == self.root_ref() {
			error!("Attempted to remove root instance: {id:?}");
			return;
		}

		let mut to_remove = vec![id];

		fn walk(id: Ref, dom: &WeakDom, to_remove: &mut Vec<Ref>) {
			let instance = dom.get_by_ref(id).unwrap();

			for child in instance.children() {
				to_remove.push(*child);
				walk(*child, dom, to_remove);
			}
		}

		walk(id, &self.dom, &mut to_remove);

		for id in to_remove {
			self.remove_meta(id);
		}

		self.dom.destroy(id);
	}

	pub fn get_instance(&self, id: Ref) -> Option<&Instance> {
		self.dom.get_by_ref(id)
	}

	pub fn get_instance_mut(&mut self, id: Ref) -> Option<&mut Instance> {
		self.generation += 1;
		self.source_hashes.get_mut().unwrap().remove(&id);
		self.dom.get_by_ref_mut(id)
	}

	/// A missing source on a script is the empty string in the sync base.
	/// As with all other content reads, no generation bump is needed.
	pub(crate) fn script_hash(&self, id: Ref) -> Option<String> {
		let instance = self.get_instance(id)?;
		if !crate::util::is_script(&instance.class) {
			return None;
		}
		let mut hashes = crate::lock!(self.source_hashes);
		Some(
			hashes
				.entry(id)
				.or_insert_with(|| {
					let source = match instance.properties.get(&ustr("Source")) {
						Some(Variant::String(source)) => source.as_str(),
						_ => "",
					};
					source_hash(source)
				})
				.clone(),
		)
	}

	/// Verification reads the file outside the tree lock. Only borrow a
	/// digest here if a prior sync already calculated it.
	pub(crate) fn cached_script_hash(&self, id: Ref) -> Option<String> {
		crate::lock!(self.source_hashes).get(&id).cloned()
	}

	pub fn insert_meta(&mut self, id: Ref, meta: Meta) -> Option<Meta> {
		self.generation += 1;

		for path in meta.source.paths() {
			self.path_to_ids.insert(path.to_owned(), id);
		}

		self.id_to_meta.insert(id, meta)
	}

	pub fn update_meta(&mut self, id: Ref, meta: Meta) -> Option<Meta> {
		self.generation += 1;

		let old_meta = self.id_to_meta.remove(&id);

		if let Some(old_meta) = &old_meta {
			let old = old_meta.source.paths();
			let new = meta.source.paths();

			for path in old.iter().filter(|path| !new.contains(path)) {
				Self::unmap_path(&mut self.path_to_ids, path, id);
			}

			for path in new.into_iter().filter(|path| !old.contains(path)) {
				self.path_to_ids.insert(path.to_owned(), id);
			}
		}

		self.id_to_meta.insert(id, meta);

		old_meta
	}

	pub fn remove_meta(&mut self, id: Ref) -> Option<Meta> {
		self.generation += 1;
		self.source_hashes.get_mut().unwrap().remove(&id);

		let meta = self.id_to_meta.remove(&id);

		if let Some(meta) = &meta {
			for path in meta.source.paths() {
				Self::unmap_path(&mut self.path_to_ids, path, id);
			}
		}

		meta
	}

	/// Drops one instance from a path's entry. Several instances can share a
	/// path (a project node and the directory it maps, a class change caught
	/// mid-flight), and removing one must not unmap the others — a path left
	/// with no id makes its next event resolve from the parent's level
	fn unmap_path(path_to_ids: &mut MultiMap<PathBuf, Ref>, path: &Path, id: Ref) {
		if let Some(ids) = path_to_ids.get_vec_mut(path) {
			ids.retain(|mapped| *mapped != id);

			if ids.is_empty() {
				path_to_ids.remove(path);
			}
		}
	}

	pub fn get_meta(&self, id: Ref) -> Option<&Meta> {
		self.id_to_meta.get(&id)
	}

	pub fn get_meta_mut(&mut self, id: Ref) -> Option<&mut Meta> {
		self.generation += 1;
		self.id_to_meta.get_mut(&id)
	}

	pub fn get_ids(&self, path: &Path) -> Option<&Vec<Ref>> {
		self.path_to_ids.get_vec(path)
	}

	pub fn exists(&self, id: Ref) -> bool {
		self.dom.get_by_ref(id).is_some()
	}

	pub fn inner(&self) -> &WeakDom {
		&self.dom
	}

	pub fn meta_map(&self) -> &HashMap<Ref, Meta> {
		&self.id_to_meta
	}

	pub fn id_map(&self) -> &MultiMap<PathBuf, Ref> {
		&self.path_to_ids
	}

	pub fn root(&self) -> &Instance {
		self.dom.root()
	}

	pub fn root_ref(&self) -> Ref {
		self.dom.root_ref()
	}

	pub fn place_root_refs(&self) -> &[Ref] {
		self.dom.root().children()
	}

	pub fn generation(&self) -> u64 {
		self.generation
	}
}
