use axum::{
	body::Bytes,
	extract::{Query, State},
	http::{header, StatusCode},
	response::{IntoResponse, Json, Response},
};
use log::trace;
use rbx_dom_weak::{types::Ref, ustr};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Mutex;
use tokio::task;

use crate::{
	core::{
		meta::Meta,
		snapshot::{AddedSnapshot, Snapshot},
		tree::Tree,
		Core,
	},
	server::AppState,
	util,
};

#[derive(Deserialize, Debug)]
pub struct Params {
	/// Hex ref of the subtree root; absent or all-zeros means the whole tree
	#[serde(rename = "ref")]
	instance: Option<String>,
	/// Re-pairing needs names, classes, ids, metadata and sibling order only.
	#[serde(default)]
	pairing: bool,
}

/// `GET /snapshot?ref=<hex>` — protocol v1's JSON snapshot export (Design
/// §5.2 and Phase-2 checklist item b). The msgpack `POST /snapshot` remains
/// untouched for the compat transport
pub async fn main(State(state): State<AppState>, Query(params): Query<Params>) -> Response {
	trace!("Received request: snapshot (json)");

	let instance = match &params.instance {
		None => Ref::none(),
		Some(hex) => match util::parse_ref(hex) {
			Ok(id) => id,
			Err(err) => {
				return (StatusCode::BAD_REQUEST, Json(json!({ "error": err.to_string() }))).into_response();
			}
		},
	};

	// Both tree capture and JSON encoding can be expensive. Keep them
	// off the async workers that also deliver sync frames and heartbeats.
	match task::spawn_blocking(move || render(&state, instance, params.pairing)).await {
		Ok(Some(response)) => response,
		Ok(None) => (
			StatusCode::NOT_FOUND,
			Json(json!({ "error": format!("No instance with ref {}", util::format_ref(instance)) })),
		)
			.into_response(),
		Err(err) => (
			StatusCode::INTERNAL_SERVER_ERROR,
			Json(json!({ "error": err.to_string() })),
		)
			.into_response(),
	}
}

// One immutable full-tree response per daemon, bounded even when the
// client requests many different subtrees. No per-ref or cross-project cache.
const MAX_CACHED_ROOT: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct RootCache(Mutex<Option<(u64, Bytes)>>);

/// The full export remains unchanged. This projection is only for pairing
/// existing instances after a rewrite, or connecting without an initial diff.
#[derive(Serialize)]
struct PairingNode<'a> {
	id: Ref,
	meta: &'a Meta,
	#[serde(skip_serializing_if = "Option::is_none")]
	parent: Option<Ref>,
	name: &'a str,
	class: &'a str,
	children: Vec<Self>,
}

impl<'a> PairingNode<'a> {
	fn walk(tree: &'a Tree, id: Ref, root: bool) -> Option<Self> {
		let node = tree.get_instance(id)?;
		Some(Self {
			id,
			meta: tree.get_meta(id)?,
			parent: root.then(|| node.parent()),
			name: &node.name,
			class: &node.class,
			children: node
				.children()
				.iter()
				.map(|&child| Self::walk(tree, child, false))
				.collect::<Option<Vec<_>>>()?,
		})
	}
}

fn render(state: &AppState, instance: Ref, pairing: bool) -> Option<Response> {
	if pairing {
		let tree = state.core.tree();
		let id = if instance.is_some() { instance } else { tree.root_ref() };
		return Some(Json(PairingNode::walk(&tree, id, true)?).into_response());
	}

	let json = |body: Bytes| ([(header::CONTENT_TYPE, "application/json")], body).into_response();
	// Serialize only competing full-root exports, never edits. The generation
	// and snapshot must be read under one guard. The larger encoding runs
	// after releasing that guard so an edit can proceed immediately.
	let mut cache = (!instance.is_some()).then(|| crate::lock!(state.snapshot_cache.0));
	let tree = state.core.tree();
	let generation = tree.generation();
	if let Some(Some((version, body))) = cache.as_deref() {
		if *version == generation {
			return Some(json(body.clone()));
		}
	}
	if let Some(slot) = cache.as_deref_mut() {
		*slot = None;
	}
	let mut snapshot = Core::snapshot_from(&tree, instance)?;
	drop(tree);
	strip_argon_empty(&mut snapshot);
	let body = match serde_json::to_vec(&snapshot) {
		Ok(body) => Bytes::from(body),
		Err(err) => return Some((StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()),
	};
	if let Some(mut slot) = cache {
		if body.len() <= MAX_CACHED_ROOT {
			*slot = Some((generation, body.clone()));
		}
	}
	Some(json(body))
}

/// Strips the `ArgonEmpty` marker property from every node of the snapshot,
/// exactly as the msgpack write path strips it on ingest (the marker is the
/// plugin's workaround for empty Luau maps serializing as arrays and must
/// never leak onto any JSON surface)
fn strip_argon_empty(snapshot: &mut AddedSnapshot) {
	fn walk(snapshot: &mut Snapshot) {
		snapshot.properties.remove(&ustr("ArgonEmpty"));

		for child in &mut snapshot.children {
			walk(child);
		}
	}

	snapshot.properties.remove(&ustr("ArgonEmpty"));

	for child in &mut snapshot.children {
		walk(child);
	}
}
