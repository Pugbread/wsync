//! Bulk divergence application (Design §7.4).
//!
//! **Keep Studio** is a server-driven pull with a fenced apply, per synced
//! root: the daemon pulls the divergent subtree from the plugin
//! (`read_subtree` for structure with script sources elided, chunked
//! `source_read` parts verified against the claimed SHA-256), materializes
//! the projected file tree through the regular write middleware into a
//! same-volume staging directory, then — with the VFS paused — verifies the
//! fenced disk generation did not move, swaps `live → backup` and
//! `stage → live`, refreshes the daemon tree from the swapped root (echo
//! suppressed: Studio already holds this state) and stamps baselines.
//! Roots commit in sequence; a failed root terminates the transfer with a
//! replayable partial receipt and earlier committed roots are not rolled
//! back.
//!
//! **Keep Disk** replays the staged entries over the live sync channel,
//! bracketed by one explicit plugin transaction
//! (`transaction_begin`/`transaction_finish`) so a successful pull remains
//! one Studio Undo.

use axum::{
	http::StatusCode,
	response::{IntoResponse, Json, Response},
};
use base64::Engine;
use chrono::{NaiveDateTime, Utc};
use futures_util::{stream::FuturesUnordered, StreamExt};
use log::{debug, info, warn};
use path_clean::PathClean;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr,
};
use serde_json::{json, Map, Value};
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
	fs,
	path::{Path, PathBuf},
	sync::Mutex,
	time::Duration,
};

use crate::{
	constants::{
		BACKUP_COMPLETE_MARKER, BACKUP_KEEP_COUNT, BACKUP_KEEP_DAYS, BULK_OP_TIMEOUT_MS, BULK_ROOT_MAX_BYTES,
		BULK_SCRIPT_MAX_BYTES, BULK_TRANSFER_MAX_BYTES, REQUEST_DEFAULT_TIMEOUT_MS, SOURCE_READ_CHUNK_BYTES,
	},
	core::{
		changes::Changes,
		conflict::{self, ContentState},
		meta::{Context, Meta, Source, SourceEntry, SourceKind},
		processor::{read, write},
		snapshot::Snapshot,
		tree::Tree,
	},
	lock,
	middleware::dir,
	server::{
		ws::frames::{self, codes, OpError, ServerFrame},
		AppState, DIRECTION_DISK_TO_STUDIO,
	},
	util,
	vfs::Vfs,
	Properties,
};

/// Filesystem-safe RFC 3339-shaped UTC stamp used for backup directory names
/// (`:` is replaced by `-` so the names stay valid on every platform)
const BACKUP_STAMP_FORMAT: &str = "%Y-%m-%dT%H-%M-%SZ";

/// Staging subdirectory inside a transfer's backup directory. Staged roots
/// are renamed out of it during the swap; leftovers mean the transfer never
/// completed and the directory is exempt from pruning
const STAGE_DIR: &str = ".stage";

// Plugin request plumbing

/// A failed plugin call, carrying the protocol error code so callers can
/// distinguish e.g. `NOT_FOUND` from transport failures
#[derive(Debug)]
pub struct PluginCallError {
	pub code: String,
	pub message: String,
}

impl PluginCallError {
	fn transport(message: impl Into<String>) -> Self {
		Self {
			code: codes::PLUGIN_ERROR.to_owned(),
			message: message.into(),
		}
	}
}

impl std::fmt::Display for PluginCallError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{} ({})", self.message, self.code)
	}
}

/// A failed batch drops its other in-flight reads. Remove their reply
/// slots immediately even when the peer never answers those requests.
struct PendingRequest<'a> {
	state: &'a AppState,
	id: Option<u32>,
}

impl Drop for PendingRequest<'_> {
	fn drop(&mut self) {
		if let Some(id) = self.id {
			self.state.ws.abort_request(id);
		}
	}
}

/// Sends one request to the connected WS plugin and awaits its response
pub async fn plugin_request(
	state: &AppState,
	op: &str,
	args: Value,
	timeout_ms: u64,
) -> Result<Value, PluginCallError> {
	let frames = state.ws.plugin_frames().map_err(PluginCallError::transport)?;

	let request_id = state.ws.next_request_id();
	let receiver = state.ws.register_request(request_id);
	let mut pending = PendingRequest {
		state,
		id: Some(request_id),
	};

	let frame = ServerFrame::Request {
		request_id,
		op: op.to_owned(),
		args,
		timeout_ms,
	};

	if frames.try_send(frame.to_text()).is_err() {
		return Err(PluginCallError::transport(
			"Plugin outbound queue is overloaded or the plugin disconnected",
		));
	}

	match tokio::time::timeout(Duration::from_millis(timeout_ms), receiver).await {
		Ok(Ok(response)) => {
			// resolve_request took this slot before delivering the response.
			pending.id = None;
			if response.ok {
				Ok(response.value.unwrap_or(Value::Null))
			} else {
				let error = response.error.unwrap_or_else(|| OpError {
					code: codes::PLUGIN_ERROR.to_owned(),
					message: "Plugin reported failure without error detail".to_owned(),
				});

				Err(PluginCallError {
					code: error.code,
					message: error.message,
				})
			}
		}
		Ok(Err(_)) => Err(PluginCallError::transport(
			"Studio plugin disconnected before answering",
		)),
		Err(_) => Err(PluginCallError {
			code: codes::TIMEOUT.to_owned(),
			message: format!("No plugin response to {op} within {timeout_ms} ms"),
		}),
	}
}

// Keep Disk: bracketed sync-channel replay

/// Sends a fire-and-forget request frame (used for the transaction bracket:
/// ordering on the single FIFO plugin channel is the guarantee; the plugin's
/// response is routed and dropped)
fn send_bracket_op(state: &AppState, frames: &tokio::sync::mpsc::Sender<String>, op: &str, args: Value) -> bool {
	let request_id = state.ws.next_request_id();

	// Register (and drop) the response slot so the plugin's answer resolves
	// silently instead of logging an unknown-request warning
	drop(state.ws.register_request(request_id));

	let frame = ServerFrame::Request {
		request_id,
		op: op.to_owned(),
		args,
		timeout_ms: REQUEST_DEFAULT_TIMEOUT_MS,
	};

	let sent = frames.try_send(frame.to_text()).is_ok();

	if !sent {
		state.ws.abort_request(request_id);
	}

	sent
}

/// Replays a Keep-Disk change set directly over the plugin's frame channel,
/// bracketed by `transaction_begin` / `transaction_finish` so the whole pull
/// lands as one Studio recording (Design §7.4-B). Any frame that fails to
/// enqueue aborts the apply with `transaction_finish {commit: false}`
pub fn replay_disk_bracketed(state: &AppState, choice_id: &str, changes: Changes) -> Result<(), String> {
	let frames = state.ws.plugin_frames().map_err(str::to_owned)?;

	if !send_bracket_op(
		state,
		&frames,
		"transaction_begin",
		json!({ "name": format!("WSync: Pull {choice_id}") }),
	) {
		return Err("Failed to enqueue transaction_begin: the plugin queue is overloaded or gone".into());
	}

	let activity = frames::Event::sync_activity(DIRECTION_DISK_TO_STUDIO, &changes);

	for frame in frames::sync_frames(changes) {
		if frames.try_send(frame).is_err() {
			send_bracket_op(state, &frames, "transaction_finish", json!({ "commit": false }));

			return Err(
				"Failed to enqueue a sync frame: the plugin queue is overloaded or gone; the transaction was aborted"
					.into(),
			);
		}
	}

	if !send_bracket_op(state, &frames, "transaction_finish", json!({ "commit": true })) {
		return Err("Failed to enqueue transaction_finish: the plugin queue is overloaded or gone".into());
	}

	state.ws.emit(activity);

	Ok(())
}

// Keep Studio: pulled snapshot decoding

/// A claimed script source from `read_subtree`'s `snapshot.sources` map
#[derive(Debug, Clone)]
struct SourceClaim {
	bytes: u64,
	sha256: String,
}

/// One node of the pulled Studio subtree (AddedSnapshot shape with script
/// sources elided)
#[derive(Debug)]
struct PulledNode {
	id: String,
	name: String,
	class: String,
	properties: Map<String, Value>,
	children: Vec<PulledNode>,
}

fn parse_pulled_node(value: &Value, at: &str) -> Result<PulledNode, String> {
	let id = value
		.get("id")
		.and_then(Value::as_str)
		.ok_or_else(|| format!("{at}: missing id"))?;

	util::parse_ref(id).map_err(|err| format!("{at}: {err}"))?;

	let name = value
		.get("name")
		.and_then(Value::as_str)
		.ok_or_else(|| format!("{at}: missing name"))?;

	let class = value
		.get("class")
		.and_then(Value::as_str)
		.ok_or_else(|| format!("{at}: missing class"))?;

	let properties = match value.get("properties") {
		None | Some(Value::Null) => Map::new(),
		Some(Value::Object(map)) => map.clone(),
		Some(_) => return Err(format!("{at}: properties must be an object")),
	};

	let mut children = Vec::new();

	if let Some(list) = value.get("children") {
		let list = list
			.as_array()
			.ok_or_else(|| format!("{at}: children must be an array"))?;

		for (index, child) in list.iter().enumerate() {
			children.push(parse_pulled_node(child, &format!("{at}.children[{index}]"))?);
		}
	}

	Ok(PulledNode {
		id: id.to_owned(),
		name: name.to_owned(),
		class: class.to_owned(),
		properties,
		children,
	})
}

/// Parses a `read_subtree` response: the pulled root node plus the sibling
/// `sources` claim map covering every script in the subtree
fn parse_read_subtree(value: &Value) -> Result<(PulledNode, HashMap<String, SourceClaim>), String> {
	let snapshot = value
		.get("snapshot")
		.ok_or("read_subtree response is missing the snapshot field")?;

	let node = parse_pulled_node(snapshot, "snapshot")?;

	let mut sources = HashMap::new();

	if let Some(map) = snapshot.get("sources") {
		let map = map.as_object().ok_or("snapshot.sources must be an object")?;

		for (reference, claim) in map {
			util::parse_ref(reference).map_err(|err| format!("snapshot.sources key: {err}"))?;

			let bytes = claim
				.get("bytes")
				.and_then(Value::as_u64)
				.ok_or_else(|| format!("snapshot.sources[{reference}]: missing bytes"))?;

			let sha256 = claim
				.get("sha256")
				.and_then(Value::as_str)
				.ok_or_else(|| format!("snapshot.sources[{reference}]: missing sha256"))?;

			sources.insert(
				reference.clone(),
				SourceClaim {
					bytes,
					sha256: sha256.to_lowercase(),
				},
			);
		}
	}

	Ok((node, sources))
}

// Base64 and envelope overhead still fit comfortably inside 512 KiB.
// Each part is one complete source, so batches never share a cursor.
const SOURCE_BATCH_MAX_PARTS: usize = 64;
const SOURCE_BATCH_MAX_BYTES: u64 = 256 * 1024;

fn append_part(value: &Value, reference: &str, claim: &SourceClaim, assembled: &mut Vec<u8>) -> Result<bool, String> {
	let data = value
		.get("data")
		.and_then(Value::as_str)
		.ok_or_else(|| format!("source_read for {reference}: missing data"))?;

	let eof = value.get("eof").and_then(Value::as_bool).unwrap_or(false);

	let total = value
		.get("totalBytes")
		.and_then(Value::as_u64)
		.ok_or_else(|| format!("source_read for {reference}: missing totalBytes"))?;

	if total != claim.bytes {
		return Err(format!(
			"source_read for {reference}: totalBytes {total} contradicts the read_subtree claim of {} bytes",
			claim.bytes
		));
	}

	if data.len() as u64 > SOURCE_READ_CHUNK_BYTES.div_ceil(3) * 4 {
		return Err(format!(
			"source_read for {reference}: encoded part exceeds the chunk bound"
		));
	}

	let before = assembled.len();
	base64::engine::general_purpose::STANDARD
		.decode_vec(data, assembled)
		.map_err(|err| format!("source_read for {reference}: invalid base64: {err}"))?;

	let added = assembled.len() - before;
	if added as u64 > SOURCE_READ_CHUNK_BYTES {
		return Err(format!(
			"source_read for {reference}: part of {added} bytes exceeds the {SOURCE_READ_CHUNK_BYTES}-byte chunk bound"
		));
	}

	if added == 0 && !eof {
		return Err(format!("source_read for {reference} made no progress"));
	}

	if assembled.len() as u64 > claim.bytes {
		return Err(format!(
			"source_read for {reference} returned more bytes than the claimed {}",
			claim.bytes
		));
	}

	Ok(eof)
}

fn verify_source(reference: &str, claim: &SourceClaim, assembled: Vec<u8>) -> Result<Vec<u8>, String> {
	if assembled.len() as u64 != claim.bytes {
		return Err(format!(
			"source_read for {reference} ended at {} bytes, expected {}",
			assembled.len(),
			claim.bytes
		));
	}

	let digest = util::sha256_hex(&assembled);

	if digest != claim.sha256 {
		return Err(format!(
			"SHA-256 mismatch for {reference}: assembled {digest}, claimed {}",
			claim.sha256
		));
	}

	Ok(assembled)
}

/// Pulls one script source through chunked `source_read` calls and verifies
/// the assembled bytes against the claimed length and SHA-256 (mismatch =
/// abort, per the pinned contract)
async fn pull_source(state: &AppState, reference: &str, claim: &SourceClaim) -> Result<Vec<u8>, String> {
	let mut assembled: Vec<u8> = Vec::with_capacity(claim.bytes as usize);

	loop {
		let value = plugin_request(
			state,
			"source_read",
			json!({
				"ref": reference,
				"offset": assembled.len() as u64,
				"maxLen": SOURCE_READ_CHUNK_BYTES,
			}),
			BULK_OP_TIMEOUT_MS,
		)
		.await
		.map_err(|err| format!("source_read for {reference} failed: {err}"))?;

		if append_part(&value, reference, claim, &mut assembled)? {
			return verify_source(reference, claim, assembled);
		}
	}
}

type SourceGroup<'a> = Vec<(&'a String, &'a SourceClaim)>;

// At most 768 KiB of raw source responses in flight. Large scripts keep
// their sequential offset cursor and older peers still receive one at a time.
const SOURCE_GROUPS_IN_FLIGHT: usize = 3;

/// Distribute the largest scripts across the minimum possible number of
/// groups first. Open another group only if even the lightest remaining one
/// cannot fit a part. Neither the count nor byte limit may be exceeded.
fn source_groups(mut small: SourceGroup<'_>) -> Vec<SourceGroup<'_>> {
	let bytes: u64 = small.iter().map(|(_, claim)| claim.bytes.max(1)).sum();
	let target = small
		.len()
		.div_ceil(SOURCE_BATCH_MAX_PARTS)
		.max(bytes.div_ceil(SOURCE_BATCH_MAX_BYTES) as usize);
	if target == 0 {
		return Vec::new();
	}
	if target == 1 {
		return vec![small];
	}
	small.sort_unstable_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(b.0)));
	let mut groups = vec![Vec::new(); target];
	let mut space: BinaryHeap<_> = (0..target).map(|i| Reverse((0u64, 0usize, i))).collect();

	for (reference, claim) in small {
		let cost = claim.bytes.max(1);
		let (used, index) = match space.peek() {
			Some(&Reverse((used, _, index))) if used + cost <= SOURCE_BATCH_MAX_BYTES => {
				space.pop();
				(used, index)
			}
			_ => {
				groups.push(Vec::new());
				(0, groups.len() - 1)
			}
		};
		let group = &mut groups[index];
		group.push((reference, claim));
		if group.len() < SOURCE_BATCH_MAX_PARTS && used + cost < SOURCE_BATCH_MAX_BYTES {
			space.push(Reverse((used + cost, group.len(), index)));
		}
	}
	groups
}

async fn pull_group(state: &AppState, entries: SourceGroup<'_>) -> Result<Vec<(String, Vec<u8>)>, String> {
	if let [(reference, claim)] = entries.as_slice() {
		return Ok(vec![(
			(*reference).clone(),
			pull_source(state, reference, claim).await?,
		)]);
	}

	let requests: Vec<_> = entries
		.iter()
		.map(|(reference, claim)| json!({ "ref": reference, "maxLen": claim.bytes.max(1) }))
		.collect();
	let value = plugin_request(state, "source_read", json!({ "entries": requests }), BULK_OP_TIMEOUT_MS)
		.await
		.map_err(|err| format!("batched source_read failed: {err}"))?;
	let parts = value
		.get("parts")
		.and_then(Value::as_array)
		.ok_or("batched source_read: missing parts")?;
	if parts.len() != entries.len() {
		return Err(format!(
			"batched source_read: got {} parts for {} scripts",
			parts.len(),
			entries.len()
		));
	}

	let mut verified = Vec::with_capacity(entries.len());
	for ((reference, claim), part) in entries.into_iter().zip(parts) {
		if part.get("ref").and_then(Value::as_str) != Some(reference) {
			return Err(format!("batched source_read: missing or out-of-order ref {reference}"));
		}
		let mut bytes = Vec::with_capacity(claim.bytes as usize);
		if !append_part(part, reference, claim, &mut bytes)? {
			return Err(format!("batched source_read for {reference}: incomplete source"));
		}
		verified.push((reference.clone(), verify_source(reference, claim, bytes)?));
	}
	Ok(verified)
}

/// A single differing script can send the whole root through this path.
/// Reuse a source only if the *current manifest* proves byte identity. No
/// newline normalization, mtimes or previous sync baselines participate.
/// Keep the lock local and release it before waiting for any plugin calls.
fn matching_sources(state: &AppState, claims: &HashMap<String, SourceClaim>) -> HashMap<String, Vec<u8>> {
	let mut matches = HashMap::with_capacity(claims.len());
	let tree = state.core.tree();
	let source_key = ustr("Source");
	for (reference, claim) in claims {
		let Ok(id) = util::parse_ref(reference) else {
			continue;
		};
		let Some(instance) = tree.get_instance(id) else {
			continue;
		};
		let Some(Variant::String(source)) = instance.properties.get(&source_key) else {
			continue;
		};
		if source.len() as u64 != claim.bytes {
			continue;
		}
		// Only use a comparison hash for a byte-exact manifest if the
		// comparison cannot have normalized any line endings.
		let digest = if source.contains('\r') {
			util::sha256_hex(source.as_bytes())
		} else if let Some(hash) = tree.script_hash(id) {
			hash
		} else {
			continue;
		};
		if digest == claim.sha256 {
			matches.insert(reference.clone(), source.as_bytes().to_vec());
		}
	}
	matches
}

async fn pull_sources(
	state: &AppState,
	value: &Value,
	claims: &HashMap<String, SourceClaim>,
) -> Result<HashMap<String, Vec<u8>>, String> {
	// An older plugin does not advertise the extension. Do not retry a
	// malformed batch as individual reads: it may already have consumed
	// the captures, and a faulty reply must fail the fenced operation.
	let batch = value.get("sourceReadBatch").and_then(Value::as_u64) == Some(1);
	let mut sources = if batch && !claims.is_empty() {
		matching_sources(state, claims)
	} else {
		HashMap::with_capacity(claims.len())
	};
	let mut small = Vec::new();
	for (reference, claim) in claims {
		if batch && sources.contains_key(reference) {
			continue;
		}
		if batch && claim.bytes <= SOURCE_READ_CHUNK_BYTES {
			small.push((reference, claim));
		} else {
			sources.insert(reference.clone(), pull_source(state, reference, claim).await?);
		}
	}

	// Each group owns distinct refs and completes independently. Reply IDs
	// select the request, then ref, length, EOF and SHA are verified within it.
	let mut inflight = FuturesUnordered::new();
	for group in source_groups(small) {
		inflight.push(pull_group(state, group));
		if inflight.len() == SOURCE_GROUPS_IN_FLIGHT {
			if let Some(result) = inflight.next().await {
				sources.extend(result?);
			}
		}
	}
	while let Some(result) = inflight.next().await {
		sources.extend(result?);
	}
	Ok(sources)
}

/// Pulls the sources of the `wanted` scripts (by ref) under one served root,
/// through the same batched, verified pipeline as a full pull
pub async fn pull_root_sources(
	state: &AppState,
	root_name: &str,
	wanted: &HashSet<String>,
) -> Result<HashMap<String, Vec<u8>>, String> {
	let root = resolve_root(state, root_name)?.id;

	let value = plugin_request(
		state,
		"read_subtree",
		json!({ "ref": util::format_ref(root) }),
		BULK_OP_TIMEOUT_MS,
	)
	.await
	.map_err(|err| format!("read_subtree for {root_name} failed: {err}"))?;

	let (_, claims) = parse_read_subtree(&value)?;
	let mut selected = HashMap::new();

	for (reference, claim) in claims.into_iter().filter(|(reference, _)| wanted.contains(reference)) {
		if claim.bytes > BULK_SCRIPT_MAX_BYTES {
			return Err(format!(
				"script {reference} is over the {BULK_SCRIPT_MAX_BYTES}-byte bound"
			));
		}

		selected.insert(reference, claim);
	}

	pull_sources(state, &value, &selected).await
}

/// Converts a pulled node into a core snapshot, attaching verified script
/// sources. The `ArgonEmpty` wire marker is stripped exactly as on every
/// other decode path
fn to_snapshot(node: PulledNode, sources: &mut HashMap<String, Vec<u8>>) -> Result<Snapshot, String> {
	let id = util::parse_ref(&node.id).map_err(|err| err.to_string())?;

	let mut properties = node.properties;
	properties.remove("ArgonEmpty");
	properties.remove("Source");

	let mut properties: Properties = serde_json::from_value(Value::Object(properties))
		.map_err(|err| format!("{}: failed to decode properties: {err}", node.name))?;

	if util::is_script(&node.class) {
		let bytes = sources
			.remove(&node.id)
			.ok_or_else(|| format!("script {} ({}) has no source entry", node.name, node.id))?;

		let source =
			String::from_utf8(bytes).unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());

		properties.insert(ustr("Source"), Variant::String(source));
	}

	let mut children = Vec::with_capacity(node.children.len());

	for child in node.children {
		children.push(to_snapshot(child, sources)?);
	}

	Ok(Snapshot::new()
		.with_id(id)
		.with_name(&node.name)
		.with_class(&node.class)
		.with_properties(properties)
		.with_children(children))
}

/// Pulls Studio's copy of one instance (with everything under it) and writes
/// it into `stage_root` through the write middleware under `context` — the
/// files a Studio → disk write would produce there. Returns the entries
/// written directly into `stage_root` (the instance's file or folder, and an
/// adjacent `.meta.json` when it needs one); empty when nothing under the
/// instance has a file form in `context`'s scope.
///
/// Rojo scope keeps these in the backlog before its connect lets disk replace
/// what Studio holds, so a Studio edit Rojo would discard stays recoverable
pub async fn stage_studio_copy(
	state: &AppState,
	reference: &str,
	context: &Context,
	stage_root: &Path,
) -> Result<Vec<PathBuf>, String> {
	let value = plugin_request(state, "read_subtree", json!({ "ref": reference }), BULK_OP_TIMEOUT_MS)
		.await
		.map_err(|err| format!("read_subtree for {reference} failed: {err}"))?;

	let (pulled, claims) = parse_read_subtree(&value)?;
	for (script, claim) in &claims {
		if claim.bytes > BULK_SCRIPT_MAX_BYTES {
			return Err(format!("{script} is larger than one transfer carries"));
		}
	}
	let sources = pull_sources(state, &value, &claims).await?;

	// The pulled instance is staged as the one child of a scratch folder
	let wrapper = PulledNode {
		id: util::format_ref(Ref::new()),
		name: String::new(),
		class: String::from("Folder"),
		properties: Map::new(),
		children: vec![pulled],
	};

	materialize_stage(stage_root, "Studio", "Folder", wrapper, sources, context)?;

	let mut written: Vec<PathBuf> = fs::read_dir(stage_root)
		.map_err(|err| format!("failed to read {}: {err}", stage_root.display()))?
		.filter_map(|entry| entry.ok().map(|entry| entry.path()))
		.collect();

	written.sort();

	Ok(written)
}

// Keep Studio: staging, fencing, swapping

/// Studio-first apply options (Design §7.0, three-way since the sync base):
/// what the connect decided per path, applied under the fence right before
/// the swap. Studio's projection is staged whole; these adjust it where disk
/// wins and keep a copy of every disk original that is about to lose
#[derive(Debug, Default)]
pub struct StudioFirstOptions {
	/// The workspace the live paths are relative to, and the directory their
	/// preserved originals are copied into (same relative layout)
	pub workspace_dir: PathBuf,
	pub staging: PathBuf,
	/// Live files whose disk original must be preserved before Studio's
	/// version replaces them
	pub preserve: Vec<PathBuf>,
	/// Disk-only live paths (file or directory): preserved too, and reported
	/// when Studio's staged projection turns out to claim the same path
	pub disk_only: Vec<PathBuf>,
	/// Disk wins over a differing instance: its live files (File/Data
	/// entries) replace the staged ones, provided both sides lay the instance
	/// out as the same files
	pub keep_live: Vec<(Ref, Vec<PathBuf>)>,
	/// Disk deleted a Studio-only instance and wins: its staged files never
	/// reach disk
	pub drop_staged: Vec<Ref>,
	pub report: Mutex<StudioFirstReport>,
}

impl StudioFirstOptions {
	/// Where the preserved original of `live` goes
	pub fn preserved_path(&self, live: &Path) -> PathBuf {
		self.staging
			.join(live.strip_prefix(&self.workspace_dir).unwrap_or(live))
	}
}

/// What the fenced apply did with the options, read back by the connect
#[derive(Debug, Default)]
pub struct StudioFirstReport {
	/// Every live path whose original was copied into staging
	pub preserved: HashSet<PathBuf>,
	/// Disk-only paths Studio's projection also claims: their live bytes did
	/// not survive the swap, so they are neither "only on disk" nor pushable
	pub claimed: HashSet<PathBuf>,
	/// `keep_live` instances laid out differently on the two sides: Studio's
	/// version took the path and the live originals were preserved instead
	pub demoted: Vec<Ref>,
}

/// Copies a file or a whole directory to `target`, creating parents
fn preserve_path(live: &Path, target: &Path) -> Result<(), String> {
	let copy = || -> std::io::Result<()> {
		if let Some(parent) = target.parent() {
			fs::create_dir_all(parent)?;
		}

		if live.is_dir() {
			copy_dir(live, target)
		} else {
			fs::copy(live, target).map(|_| ())
		}
	};

	copy().map_err(|err| format!("failed to preserve {} into the backlog staging: {err}", live.display()))
}

fn copy_dir(source: &Path, target: &Path) -> std::io::Result<()> {
	fs::create_dir_all(target)?;

	for entry in fs::read_dir(source)? {
		let entry = entry?;
		let to = target.join(entry.file_name());

		if entry.file_type()?.is_dir() {
			copy_dir(&entry.path(), &to)?;
		} else {
			fs::copy(entry.path(), &to)?;
		}
	}

	Ok(())
}

/// The File/Data paths an instance is written as, in `tree`
pub fn file_entries(tree: &Tree, id: Ref) -> Vec<PathBuf> {
	tree.get_meta(id)
		.map(|meta| {
			meta.source
				.relevant()
				.iter()
				.filter_map(|entry| match entry {
					SourceEntry::File(path) | SourceEntry::Data(path) => Some(path.clone()),
					_ => None,
				})
				.collect()
		})
		.unwrap_or_default()
}

/// Applies the three-way adjustments to one staged root. Runs under the
/// fence with the VFS paused, before the overlay
fn prepare_stage(
	options: &StudioFirstOptions,
	live_dir: &Path,
	stage_root: &Path,
	scratch: &Tree,
) -> Result<(), String> {
	let mut report = lock!(options.report);

	// Disk originals first: nothing below may touch the live tree, but the
	// copies have to exist before the swap moves it away
	for live in options.preserve.iter().chain(&options.disk_only) {
		if live.starts_with(live_dir) && live.exists() {
			preserve_path(live, &options.preserved_path(live))?;
			report.preserved.insert(live.clone());
		}
	}

	for live in &options.disk_only {
		if let Ok(relative) = live.strip_prefix(live_dir) {
			if stage_root.join(relative).exists() {
				report.claimed.insert(live.clone());
			}
		}
	}

	for (id, live_files) in &options.keep_live {
		let live_files: Vec<&PathBuf> = live_files.iter().filter(|path| path.starts_with(live_dir)).collect();

		if live_files.is_empty() {
			continue;
		}

		let live_relative: BTreeSet<&Path> = live_files
			.iter()
			.filter_map(|path| path.strip_prefix(live_dir).ok())
			.collect();

		let staged = file_entries(scratch, *id);
		let staged_relative: BTreeSet<&Path> = staged
			.iter()
			.filter_map(|path| path.strip_prefix(stage_root).ok())
			.collect();

		if live_relative == staged_relative && live_files.iter().all(|path| path.is_file()) {
			for relative in live_relative {
				fs::copy(live_dir.join(relative), stage_root.join(relative))
					.map_err(|err| format!("failed to keep the disk version of {}: {err}", relative.display()))?;
			}
		} else {
			// Studio lays the instance out differently (a child only one side
			// has, a sidecar only one side writes): Studio's version takes the
			// path and the disk original is kept instead of pushed
			for live in live_files {
				if live.exists() {
					preserve_path(live, &options.preserved_path(live))?;
					report.preserved.insert(live.clone());
				}
			}

			report.demoted.push(*id);
		}
	}

	for id in &options.drop_staged {
		let Some(meta) = scratch.get_meta(*id) else {
			continue;
		};

		for entry in meta.source.relevant() {
			let path = entry.path();

			if !path.starts_with(stage_root) || path == stage_root {
				continue;
			}

			let removed = if path.is_dir() {
				fs::remove_dir_all(path)
			} else if path.exists() {
				fs::remove_file(path)
			} else {
				Ok(())
			};

			removed.map_err(|err| format!("failed to drop the staged {}: {err}", path.display()))?;
		}
	}

	Ok(())
}

/// Carries unclaimed live entries forward into the staged root (Design §7.0):
/// any file or directory the staged projection does not claim — disk-only
/// projection files and out-of-projection files alike — is copied in, so the
/// swap cannot displace it into the backup. Claimed paths (same relative
/// path exists in the stage) keep their staged Studio content
fn overlay_unclaimed(live: &Path, stage: &Path) -> Result<(), String> {
	fn walk(live: &Path, stage: &Path) -> std::io::Result<()> {
		for entry in fs::read_dir(live)? {
			let entry = entry?;
			let staged = stage.join(entry.file_name());

			if entry.file_type()?.is_dir() {
				// The stage claims a file here (folder demoted to file):
				// the live subtree is claimed-away, not carried forward
				if staged.is_file() {
					continue;
				}

				if !staged.exists() {
					fs::create_dir_all(&staged)?;
				}

				walk(&entry.path(), &staged)?;
			} else if !staged.exists() {
				fs::copy(entry.path(), &staged)?;
			}
		}

		Ok(())
	}

	walk(live, stage).map_err(|err| format!("failed to overlay unclaimed disk files into the stage: {err}"))
}

/// Whether two paths hold the same bytes (files) or the same file tree
/// (directories). Anything unreadable counts as different
pub fn same_contents(a: &Path, b: &Path) -> bool {
	match (a.is_dir(), b.is_dir()) {
		(true, true) => matches!((fingerprint_dir(a), fingerprint_dir(b)), (Ok(a), Ok(b)) if a == b),
		(false, false) => matches!((fs::read(a), fs::read(b)), (Ok(a), Ok(b)) if a == b),
		_ => false,
	}
}

/// SHA-256 of every file under `dir`, keyed by relative path — the fence
/// generation. Any difference between two captures means the disk moved
fn fingerprint_dir(dir: &Path) -> Result<BTreeMap<PathBuf, [u8; 32]>, String> {
	let mut fingerprint = BTreeMap::new();

	fn walk(base: &Path, current: &Path, fingerprint: &mut BTreeMap<PathBuf, [u8; 32]>) -> std::io::Result<()> {
		for entry in fs::read_dir(current)? {
			let entry = entry?;
			let path = entry.path();

			if entry.file_type()?.is_dir() {
				walk(base, &path, fingerprint)?;
			} else {
				let bytes = fs::read(&path)?;
				let relative = path.strip_prefix(base).unwrap_or(&path).to_owned();

				fingerprint.insert(relative, util::sha256(&bytes));
			}
		}

		Ok(())
	}

	walk(dir, dir, &mut fingerprint).map_err(|err| format!("failed to read {}: {err}", dir.display()))?;

	Ok(fingerprint)
}

/// Materializes the pulled subtree into `stage_root` through the regular
/// write middleware (file/folder promotion, sidecars, name sanitization), so
/// the staged projection is byte-for-byte what syncback would produce
fn materialize_stage(
	stage_root: &Path,
	root_name: &str,
	root_class: &str,
	pulled: PulledNode,
	mut sources: HashMap<String, Vec<u8>>,
	context: &Context,
) -> Result<Tree, String> {
	let stage_vfs = Vfs::new(false);

	dir::write_dir(stage_root, &stage_vfs).map_err(|err| format!("failed to create the staging root: {err}"))?;

	let root_meta = Meta::new()
		.with_context(context)
		.with_source(Source::directory(stage_root));

	let root_snapshot = Snapshot::new()
		.with_name(root_name)
		.with_class(root_class)
		.with_meta(root_meta);

	let mut scratch = Tree::new(root_snapshot);
	let scratch_root = scratch.root_ref();

	for child in pulled.children {
		let name = child.name.clone();
		let snapshot = to_snapshot(child, &mut sources)?;

		write::apply_addition(snapshot.into_added(scratch_root), &mut scratch, &stage_vfs)
			.map_err(|err| format!("failed to stage {name}: {err:#}"))?;
	}

	Ok(scratch)
}

/// Everything needed to apply one root, resolved from the live tree up front
/// so no lock is held across plugin awaits
struct RootTarget {
	id: rbx_dom_weak::types::Ref,
	class: String,
	live_dir: PathBuf,
	context: Context,
}

fn resolve_root(state: &AppState, root_name: &str) -> Result<RootTarget, String> {
	let tree = state.core.tree();

	let id = tree
		.root()
		.children()
		.iter()
		.copied()
		.find(|child| tree.get_instance(*child).is_some_and(|child| child.name == root_name))
		.ok_or_else(|| format!("{root_name} is not a served root"))?;

	let meta = tree
		.get_meta(id)
		.ok_or_else(|| format!("{root_name} has no sync metadata"))?;

	let live_dir = match meta.source.get() {
		SourceKind::Project(_, project_path, node, _) => node
			.path
			.as_ref()
			.map(|custom| project_path.with_file_name(custom.path()).clean()),
		SourceKind::Path(path) => Some(path.clone()),
		SourceKind::None => None,
	}
	.or_else(|| {
		meta.source.relevant().iter().find_map(|entry| match entry {
			SourceEntry::Folder(path) => Some(path.clone()),
			_ => None,
		})
	})
	.ok_or_else(|| {
		format!("{root_name} has no directory backing ($path); only directory-backed roots support the fenced apply")
	})?;

	let class = tree
		.get_instance(id)
		.map(|instance| instance.class.to_string())
		.unwrap_or_else(|| root_name.to_owned());

	Ok(RootTarget {
		id,
		class,
		live_dir,
		context: meta.context.clone(),
	})
}

/// Applies one root: pull → stage → fence → (preserve + overlay when
/// studio-first) → swap → refresh tree → stamp baselines. Returns the backup
/// name (`<transfer>/<root>`) on success
async fn apply_root(
	state: &AppState,
	transfer_dir: &Path,
	transfer_name: &str,
	root_name: &str,
	transfer_bytes: &mut u64,
	studio_first: Option<&StudioFirstOptions>,
) -> Result<String, String> {
	let target = resolve_root(state, root_name)?;

	// A missing live directory is not a failure: the root is mapped but has
	// nothing on disk yet (a fresh clone, or the folder was deleted precisely
	// so Studio could repopulate it). Refusing here would leave the only path
	// that rebuilds it — pulling Studio down — permanently blocked, so create
	// it and let the apply fill it. An empty directory fences and swaps like
	// any other.
	if !target.live_dir.is_dir() {
		fs::create_dir_all(&target.live_dir).map_err(|err| {
			format!(
				"could not create the live directory {} for {root_name}: {err}",
				target.live_dir.display()
			)
		})?;
	}

	// The fence generation: captured before anything is pulled, verified
	// again under the pause right before the swap
	let fence = fingerprint_dir(&target.live_dir)?;

	// Pull structure
	let value = plugin_request(
		state,
		"read_subtree",
		json!({ "ref": util::format_ref(target.id) }),
		BULK_OP_TIMEOUT_MS,
	)
	.await
	.map_err(|err| format!("read_subtree for {root_name} failed: {err}"))?;

	let (pulled, claims) = parse_read_subtree(&value)?;

	// Byte budgets (Design §7.4-A)
	let mut root_bytes = 0u64;

	for (reference, claim) in &claims {
		if claim.bytes > BULK_SCRIPT_MAX_BYTES {
			return Err(format!(
				"script {reference} claims {} bytes, over the {BULK_SCRIPT_MAX_BYTES}-byte per-script bound",
				claim.bytes
			));
		}

		root_bytes += claim.bytes;
	}

	if root_bytes > BULK_ROOT_MAX_BYTES {
		return Err(format!(
			"{root_name} carries {root_bytes} source bytes, over the {BULK_ROOT_MAX_BYTES}-byte per-root bound"
		));
	}

	*transfer_bytes += root_bytes;

	if *transfer_bytes > BULK_TRANSFER_MAX_BYTES {
		return Err(format!("the transfer exceeds the {BULK_TRANSFER_MAX_BYTES}-byte bound"));
	}

	// Pull sources (chunked, hash-verified)
	let sources = pull_sources(state, &value, &claims).await?;

	// Stage the complete same-volume copy
	let stage_root = transfer_dir.join(STAGE_DIR).join(root_name);

	fs::create_dir_all(transfer_dir.join(STAGE_DIR))
		.map_err(|err| format!("failed to create the staging directory: {err}"))?;

	let scratch = materialize_stage(&stage_root, root_name, &target.class, pulled, sources, &target.context)?;

	// Fence, swap and refresh — synchronous, VFS paused throughout
	let backup_path = transfer_dir.join(root_name);
	let vfs = state.core.vfs();

	vfs.pause();

	let swapped = (|| -> Result<(), String> {
		let current = fingerprint_dir(&target.live_dir)?;

		if current != fence {
			return Err(format!(
				"the contents of {} changed while the apply was running; refusing to overwrite this root",
				target.live_dir.display()
			));
		}

		if let Some(options) = studio_first {
			// The fence just proved these bytes are the generation the
			// comparison ran against (Design §7.0)
			prepare_stage(options, &target.live_dir, &stage_root, &scratch)?;

			// Disk-only and out-of-projection files stay on the live disk:
			// the stage is overlaid so the swap carries them forward instead
			// of displacing them into the backup
			overlay_unclaimed(&target.live_dir, &stage_root)?;
		}

		// The watch must move off the directory before it is renamed away
		// (inotify-style watchers follow inodes, not paths)
		vfs.unwatch(&target.live_dir).ok();

		fs::rename(&target.live_dir, &backup_path)
			.map_err(|err| format!("failed to move the live root into the backup: {err}"))?;

		if let Err(err) = fs::rename(&stage_root, &target.live_dir) {
			// A failed swap restores the backup (Design §7.4-A)
			let restored = fs::rename(&backup_path, &target.live_dir).is_ok();
			vfs.watch(&target.live_dir, true).ok();

			return Err(format!(
				"failed to swap the staged root into place: {err}; the backup was {}",
				if restored { "restored" } else { "NOT restored" }
			));
		}

		vfs.watch(&target.live_dir, true).ok();

		Ok(())
	})();

	if let Err(message) = swapped {
		vfs.resume();
		return Err(message);
	}

	// Refresh the daemon tree from the swapped root. The resulting changes
	// are dropped deliberately — Studio already holds exactly this state
	// (it is where the bytes came from), so replaying them would be an echo
	{
		let mut tree = state.core.tree();

		read::process_changes(target.id, &mut tree, &vfs);

		// Baselines stamp for every touched instance (Design §7.4): both
		// sides provably agree on the swapped content
		let engine = state.core.conflicts();

		for id in conflict::subtree_refs(&tree, target.id) {
			if let Some(instance) = tree.get_instance(id) {
				let content = ContentState::new(&instance.name, &instance.class, &instance.properties);

				engine.stamp(id, content.hash);
			}
		}
	}

	vfs.resume();

	info!("Keep-Studio apply committed root {root_name} (backup {transfer_name}/{root_name})");

	Ok(format!("{transfer_name}/{root_name}"))
}

/// Runs the fenced per-root apply for every staged root in sequence. Returns
/// the backup names on success, or the pinned failure payload with its HTTP
/// status (the terminal, replayable partial receipt — earlier committed roots
/// stand, never rolled back, and their backups are preserved indefinitely
/// because the transfer never marks complete)
pub async fn apply_roots(
	state: &AppState,
	transfer_id: &str,
	staged_roots: &BTreeSet<String>,
	studio_first: Option<&StudioFirstOptions>,
) -> Result<Vec<String>, (StatusCode, Value)> {
	if staged_roots.is_empty() {
		return Ok(Vec::new());
	}

	let backups_root = state.core.project().state_dir();

	prune_backups(&backups_root);

	let stamp = Utc::now().format(BACKUP_STAMP_FORMAT);
	let transfer_name = format!("{stamp}-{transfer_id}");
	let transfer_dir = backups_root.join(&transfer_name);

	if let Err(err) = fs::create_dir_all(&transfer_dir) {
		return Err((
			StatusCode::INTERNAL_SERVER_ERROR,
			json!({
				"ok": false,
				"error": format!("Failed to create the backup directory: {err}"),
			}),
		));
	}

	let mut committed: Vec<Value> = Vec::new();
	let mut backups: Vec<String> = Vec::new();
	let mut transfer_bytes = 0u64;

	for root_name in staged_roots {
		let applied = apply_root(
			state,
			&transfer_dir,
			&transfer_name,
			root_name,
			&mut transfer_bytes,
			studio_first,
		)
		.await;

		match applied {
			Ok(backup) => {
				committed.push(json!({
					"root": root_name,
					"backup": backup,
					"recoveryAction": "restoreBackup",
				}));
				backups.push(backup);
			}
			Err(error) => {
				warn!("Keep-Studio apply failed at root {root_name}: {error}");

				return Err((
					StatusCode::OK,
					json!({
						"ok": false,
						"action": "partial",
						"recoveryRequired": true,
						"failedRoot": root_name,
						"error": error,
						"committedRoots": committed,
					}),
				));
			}
		}
	}

	// The completion marker is what makes this transfer's backups prunable
	let marker = json!({
		"choiceId": transfer_id,
		"completedAt": Utc::now().to_rfc3339(),
		"roots": staged_roots.iter().collect::<Vec<_>>(),
	});

	if let Err(err) = fs::write(transfer_dir.join(BACKUP_COMPLETE_MARKER), marker.to_string()) {
		warn!("Failed to write the backup completion marker: {err}");
	}

	// Leftover empty staging directory
	fs::remove_dir_all(transfer_dir.join(STAGE_DIR)).ok();

	prune_backups(&backups_root);

	Ok(backups)
}

/// Applies the Keep-Studio decision for every staged root in sequence,
/// producing the pinned success or partial receipt (Design §7.4-A)
pub async fn apply_keep_studio(state: &AppState, choice_id: &str, staged_roots: BTreeSet<String>) -> Response {
	match apply_roots(state, choice_id, &staged_roots, None).await {
		Ok(backups) => Json(json!({
			"ok": true,
			"applied": true,
			"direction": "studio",
			"backups": backups,
		}))
		.into_response(),
		Err((status, payload)) => (status, Json(payload)).into_response(),
	}
}

// Backup pruning

/// Age of a transfer directory, derived from the stamp prefix of its name
/// (`YYYY-MM-DDTHH-MM-SSZ-...`). Unparseable names count as fresh so they
/// are only ever pruned by the count rule
fn transfer_age_days(name: &str) -> Option<i64> {
	let stamp = name.get(..20)?;
	let parsed = NaiveDateTime::parse_from_str(stamp, BACKUP_STAMP_FORMAT).ok()?;

	Some((Utc::now().naive_utc() - parsed).num_days())
}

/// Prunes completed-transfer backups: older than `BACKUP_KEEP_DAYS` or
/// beyond the newest `BACKUP_KEEP_COUNT`. Directories without the completion
/// marker are partial or in-flight transfers and are never touched
pub fn prune_backups(backups_root: &Path) {
	let Ok(entries) = fs::read_dir(backups_root) else {
		return;
	};

	let mut completed: Vec<(String, PathBuf)> = entries
		.filter_map(|entry| {
			let entry = entry.ok()?;
			let path = entry.path();

			if !path.is_dir() || !path.join(BACKUP_COMPLETE_MARKER).is_file() {
				return None;
			}

			Some((entry.file_name().to_string_lossy().into_owned(), path))
		})
		.collect();

	// The fixed-width UTC stamp prefix makes name order chronological;
	// newest first
	completed.sort_by(|(a, _), (b, _)| b.cmp(a));

	for (index, (name, path)) in completed.iter().enumerate() {
		let beyond_count = index >= BACKUP_KEEP_COUNT;
		let too_old = transfer_age_days(name).is_some_and(|days| days > BACKUP_KEEP_DAYS);

		if beyond_count || too_old {
			debug!("Pruning completed backup {name}");
			fs::remove_dir_all(path).ok();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn transfer_ages_parse_from_the_stamp_prefix() {
		let old = "2000-01-02T03-04-05Z-abcdef";
		assert!(transfer_age_days(old).unwrap() > BACKUP_KEEP_DAYS);

		let fresh = format!("{}-abc", Utc::now().format(BACKUP_STAMP_FORMAT));
		assert_eq!(transfer_age_days(&fresh), Some(0));

		assert_eq!(transfer_age_days("garbage"), None);
		assert_eq!(transfer_age_days(""), None);
	}

	#[test]
	fn prune_keeps_partials_and_the_newest_completed() {
		let scratch = tempfile::tempdir().unwrap();
		let root = scratch.path();

		let make = |name: &str, complete: bool| {
			let dir = root.join(name);
			fs::create_dir_all(&dir).unwrap();
			fs::write(dir.join("payload"), b"x").unwrap();

			if complete {
				fs::write(dir.join(BACKUP_COMPLETE_MARKER), b"{}").unwrap();
			}
		};

		// An ancient completed transfer, an ancient partial one, and more
		// recent completed transfers than the keep count
		make("2000-01-01T00-00-00Z-old-complete", true);
		make("2000-01-01T00-00-00Z-old-partial", false);

		let stamp = Utc::now().format(BACKUP_STAMP_FORMAT);

		for index in 0..(BACKUP_KEEP_COUNT + 3) {
			make(&format!("{stamp}-recent-{index:03}"), true);
		}

		prune_backups(root);

		assert!(!root.join("2000-01-01T00-00-00Z-old-complete").exists(), "age rule");
		assert!(root.join("2000-01-01T00-00-00Z-old-partial").exists(), "partials stay");

		let survivors = fs::read_dir(root)
			.unwrap()
			.filter_map(|entry| entry.ok())
			.filter(|entry| entry.path().join(BACKUP_COMPLETE_MARKER).is_file())
			.count();

		assert_eq!(survivors, BACKUP_KEEP_COUNT, "count rule keeps the newest 32");

		// The newest entries survived, the oldest recent ones went
		assert!(root
			.join(format!("{stamp}-recent-{:03}", BACKUP_KEEP_COUNT + 2))
			.exists());
		assert!(!root.join(format!("{stamp}-recent-000")).exists());
	}

	#[test]
	fn fingerprints_catch_edits_additions_and_removals() {
		let scratch = tempfile::tempdir().unwrap();
		let dir = scratch.path();

		fs::create_dir_all(dir.join("nested")).unwrap();
		fs::write(dir.join("a.luau"), b"return 1").unwrap();
		fs::write(dir.join("nested").join("b.luau"), b"return 2").unwrap();

		let base = fingerprint_dir(dir).unwrap();
		assert_eq!(base.len(), 2);
		assert_eq!(fingerprint_dir(dir).unwrap(), base);

		fs::write(dir.join("a.luau"), b"return 9").unwrap();
		assert_ne!(fingerprint_dir(dir).unwrap(), base, "edit detected");

		fs::write(dir.join("a.luau"), b"return 1").unwrap();
		fs::write(dir.join("c.luau"), b"new").unwrap();
		assert_ne!(fingerprint_dir(dir).unwrap(), base, "addition detected");

		fs::remove_file(dir.join("c.luau")).unwrap();
		fs::remove_file(dir.join("nested").join("b.luau")).unwrap();
		assert_ne!(fingerprint_dir(dir).unwrap(), base, "removal detected");
	}
}
