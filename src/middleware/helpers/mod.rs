use anyhow::Result;
use rbx_dom_weak::{types::Ref, WeakDom};

use crate::{
	core::{helpers::apply_migrations, snapshot::Snapshot},
	Properties,
};

mod markdown;
mod mesh_part;
mod snapshot;

/// Lets this process write MeshPart mesh models for the plugin (serving only)
pub fn enable_mesh_models() {
	mesh_part::enable();
}

#[inline]
pub fn save_mesh(properties: &Properties) -> Option<String> {
	let mut properties = properties.clone();
	apply_migrations("MeshPart", &mut properties);

	mesh_part::save_mesh(&properties)
}

#[inline]
pub fn snapshot_from_dom(dom: WeakDom, id: Ref) -> Result<Snapshot> {
	snapshot::snapshot_from_dom(dom, id)
}

#[inline]
pub fn markdown_to_rich_text(text: &str) -> String {
	markdown::parse(text)
}
