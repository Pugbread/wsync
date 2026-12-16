use anyhow::Result;
use std::path::{Path, PathBuf};

use super::{
	layout::{ChildKind, DirLayout},
	snapshot_child,
};
use crate::{
	core::{
		meta::{Context, Meta, Source},
		snapshot::Snapshot,
	},
	ext::PathExt,
	vfs::Vfs,
};

/// A plain folder: `children` are the entries `layout::read_layout` kept —
/// init files, shadowed forms and ignored paths are already filtered out
#[profiling::function]
pub fn read_dir(path: &Path, children: &[PathBuf], context: &Context, vfs: &Vfs) -> Result<Snapshot> {
	read_folder(path, children, None, context, vfs)
}

pub(super) fn read_folder(
	path: &Path,
	children: &[PathBuf],
	layout: Option<&DirLayout>,
	context: &Context,
	vfs: &Vfs,
) -> Result<Snapshot> {
	let name = path.get_name();

	let mut snapshot = Snapshot::new()
		.with_name(name)
		.with_meta(Meta::new().with_context(context).with_source(Source::directory(path)));

	read_children(&mut snapshot, children, layout, context, vfs)?;
	Ok(snapshot)
}

pub(super) fn read_children(
	snapshot: &mut Snapshot,
	children: &[PathBuf],
	layout: Option<&DirLayout>,
	context: &Context,
	vfs: &Vfs,
) -> Result<()> {
	let no_sidecars = layout.is_some_and(|layout| layout.no_sidecars);
	snapshot.children.reserve(children.len());
	for (index, path) in children.iter().enumerate() {
		let kind = layout
			.and_then(|layout| layout.child_kinds.get(index))
			.unwrap_or(&ChildKind::Unknown);
		if let Some(child_snapshot) = snapshot_child(path, context, vfs, kind, no_sidecars)? {
			snapshot.add_child(child_snapshot);
		}
	}

	Ok(())
}

#[profiling::function]
pub fn write_dir(path: &Path, vfs: &Vfs) -> Result<()> {
	vfs.create_dir(path)?;

	Ok(())
}
