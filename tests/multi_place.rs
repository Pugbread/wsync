//! Several places of one game over one code folder (Design §4.5): each place
//! is a project file with its own daemon, sync base and backlog, and the shared
//! roots of all of them are the same files. What has to hold: adding a place
//! never changes the shared code, a fix reaches every place whether it is open
//! or not, a place that was closed without saving does not undo one, and a
//! place the project does not list applies nothing.

mod common;

use serde_json::{json, Value};
use std::{collections::HashMap, fs, path::PathBuf, time::Duration};
use tempfile::TempDir;

use common::{
	child_ref_in, cli_json, cli_stderr, post_json, scratch_project_scoped, service_ref, source_claims,
	spawn_fake_plugin, start_daemon_for, start_daemon_in, CliSandbox, FakePlugin, FakePluginScript, TestDaemon,
};
use wsync::server::sync_base::source_hash;

const SETTLE: Duration = Duration::from_millis(600);
/// Two writer ticks: what was pushed has been recorded as agreed
const RECORDED: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(10);

const GAME: u64 = 5550001;
const LOBBY_PLACE: u64 = 7770001;
const ARENA_PLACE: u64 = 7770002;

const SHARED_A: &str = "return \"a shared\"\n";
const FIXED_A: &str = "return \"a fixed\"\n";
const OLD_A: &str = "return \"a as the arena had it\"\n";
const ARENA_ONLY: &str = "return \"arena only\"\n";
const LOBBY_MAP: &str = "return \"lobby map\"\n";

const STUDIO_ONLY_REF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb1";
const MAP_REF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2";

/// A lobby project sharing `ServerScriptService`, plus the arena added through
/// the real command
fn game(sandbox: &CliSandbox) -> TempDir {
	let dir = scratch_project_scoped(
		json!({
			"$className": "DataModel",
			"ServerScriptService": { "$path": "src/SSS" },
			"Workspace": { "$path": "src/Workspace" },
		}),
		&[
			("src/SSS/A.luau", SHARED_A),
			("src/SSS/Z.luau", "return \"z\"\n"),
			("src/Workspace/Lobby.luau", LOBBY_MAP),
		],
		None,
	);

	let output = sandbox.run(&[
		"place",
		"add",
		&ARENA_PLACE.to_string(),
		"--name",
		"arena",
		"--project",
		dir.path().to_str().unwrap(),
		"--raw",
	]);

	assert!(output.status.success(), "{}", cli_stderr(&output));

	dir
}

fn arena_file(dir: &TempDir) -> PathBuf {
	dir.path().canonicalize().unwrap().join("arena.project.json")
}

fn spare_dir() -> TempDir {
	tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

async fn compare_raw(daemon: &TestDaemon, place_id: u64, entries: Value) -> (reqwest::StatusCode, Value) {
	post_json(
		daemon,
		"/compare",
		&json!({
			"submissionId": format!("sub-{}", uuid::Uuid::new_v4()),
			"chunkIndex": 0,
			"finalChunk": true,
			"restart": true,
			"place": { "placeId": place_id, "gameId": GAME },
			"entries": entries,
		}),
	)
	.await
}

async fn compare(daemon: &TestDaemon, place_id: u64, entries: Value) -> Value {
	let (status, receipt) = compare_raw(daemon, place_id, entries).await;

	assert_eq!(status, 200, "receipt: {receipt}");
	assert_eq!(receipt["ok"], true, "receipt: {receipt}");

	receipt
}

fn entry(change: &str, reference: &str, path: &str, studio_source: Option<&str>) -> Value {
	let mut entry = json!({
		"ref": reference, "change": change, "class": "ModuleScript",
		"name": path.rsplit('/').next().unwrap(), "instancePath": path,
	});

	if let Some(source) = studio_source {
		entry["sourceSha256"] = json!(source_hash(source));
	}

	if change == "remove" {
		entry["descendants"] = json!([]);
	}

	entry
}

/// A Studio whose services hold `scripts` (service, ref, name, source)
async fn studio(daemon: &TestDaemon, scripts: &[(&str, &str, &str, &str)]) -> FakePlugin {
	let mut subtrees = HashMap::new();
	let mut sources: HashMap<String, Vec<u8>> = HashMap::new();

	for service in ["ServerScriptService", "Workspace"] {
		let root = service_ref(daemon, service).await.unwrap();
		let held: Vec<_> = scripts.iter().filter(|script| script.0 == service).collect();

		let own: HashMap<String, Vec<u8>> = held
			.iter()
			.map(|(_, reference, _, source)| (reference.to_string(), source.as_bytes().to_vec()))
			.collect();

		subtrees.insert(
			root.clone(),
			json!({
				"id": root, "name": service, "class": service, "properties": {},
				"children": held.iter().map(|(_, reference, name, _)| json!({
					"id": reference, "name": name, "class": "ModuleScript", "properties": {}, "children": [],
				})).collect::<Vec<_>>(),
				"sources": source_claims(&own),
			}),
		);
		sources.extend(own);
	}

	spawn_fake_plugin(
		daemon,
		"multi-place-plugin",
		FakePluginScript {
			subtrees,
			sources,
			..FakePluginScript::default()
		},
	)
	.await
}

fn received(plugin: &FakePlugin, kind: &str) -> Vec<Value> {
	plugin
		.frames
		.lock()
		.unwrap()
		.iter()
		.filter(|frame| frame["type"] == "sync")
		.flat_map(|frame| frame[kind].as_array().cloned().unwrap_or_default())
		.collect()
}

async fn wait_for_source(plugin: &FakePlugin, source: &str) -> bool {
	plugin
		.wait_for(WAIT, |frame| frame["type"] == "sync" && carries(frame, source))
		.await
		.is_some()
}

fn carries(frame: &Value, source: &str) -> bool {
	frame.to_string().contains(&serde_json::to_string(source).unwrap())
}

fn a_file(daemon: &TestDaemon) -> PathBuf {
	daemon.root.join("src/SSS/A.luau")
}

async fn stop(daemon: TestDaemon) -> TempDir {
	reqwest::Client::new()
		.post(daemon.http("/stop"))
		.body("")
		.send()
		.await
		.unwrap();
	assert!(daemon.wait_for_exit(Duration::from_secs(15)), "daemon never exited");

	daemon.dir
}

/// The arena's first connect: its own old `A`, a script only it has, no `Z`,
/// and its own map
async fn join_arena(daemon: &TestDaemon) -> (FakePlugin, Value, String) {
	let a = child_ref_in(daemon, "ServerScriptService", "A").await.unwrap();
	let z = child_ref_in(daemon, "ServerScriptService", "Z").await.unwrap();

	let plugin = studio(
		daemon,
		&[
			("ServerScriptService", &a, "A", OLD_A),
			("ServerScriptService", STUDIO_ONLY_REF, "ArenaOnly", ARENA_ONLY),
			("Workspace", MAP_REF, "ArenaMap", "return \"arena map\"\n"),
		],
	)
	.await;

	let receipt = compare(
		daemon,
		ARENA_PLACE,
		json!([
			entry("update", &a, "ServerScriptService/A", Some(OLD_A)),
			entry("add", &z, "ServerScriptService/Z", None),
			entry(
				"remove",
				STUDIO_ONLY_REF,
				"ServerScriptService/ArenaOnly",
				Some(ARENA_ONLY)
			),
			entry("remove", MAP_REF, "Workspace/ArenaMap", Some("return \"arena map\"\n")),
		]),
	)
	.await;

	(plugin, receipt, a)
}

#[test]
fn add_writes_a_project_that_shares_the_code_and_keeps_its_own_map() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let root = dir.path().canonicalize().unwrap().to_str().unwrap().to_owned();

	let project: Value = serde_json::from_str(&fs::read_to_string(arena_file(&dir)).unwrap()).unwrap();

	assert_eq!(project["placeIds"], json!([ARENA_PLACE]));
	assert_eq!(project["gameId"], GAME);
	assert_eq!(project["sharedRoots"], json!(["ServerScriptService"]));
	assert_eq!(project["tree"]["ServerScriptService"]["$path"], "src/SSS");
	assert_eq!(project["tree"]["Workspace"]["$path"], "places/arena/Workspace");

	// The main project did not change
	let main: Value =
		serde_json::from_str(&fs::read_to_string(dir.path().join("default.project.json")).unwrap()).unwrap();
	assert_eq!(main["placeIds"], json!([LOBBY_PLACE]));
	assert!(main.get("sharedRoots").is_none());

	let refused = |place: u64, name: &str, extra: &[&str]| {
		let place = place.to_string();
		let mut args = vec!["place", "add", &place, "--name", name, "--project", &root];
		args.extend(extra);
		let output = sandbox.run(&args);
		assert!(!output.status.success(), "place add {args:?} should be refused");
	};

	refused(ARENA_PLACE, "again", &[]);
	refused(LOBBY_PLACE, "lobby", &[]);
	refused(ARENA_PLACE + 1, "arena", &[]);
	refused(ARENA_PLACE + 1, "../escape", &[]);
	refused(ARENA_PLACE + 1, "default", &[]);
	refused(ARENA_PLACE + 1, "afk", &["--own", "NotARoot"]);

	let list = cli_json(&sandbox.run(&["place", "--project", &root, "--raw"]));
	assert_eq!(list["places"][0]["name"], "main");
	assert_eq!(list["places"][1]["name"], "arena");
	assert_eq!(list["places"][1]["state"], "not served");
	assert_eq!(list["places"][1]["outdated"], Value::Null, "never connected");

	// Naming the additional place lands on the same game
	let from_arena = cli_json(&sandbox.run(&[
		"place",
		"list",
		"--project",
		arena_file(&dir).to_str().unwrap(),
		"--raw",
	]));
	assert_eq!(from_arena, list);
}

#[tokio::test]
async fn the_first_connect_of_a_place_takes_the_shared_code_and_loses_nothing() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let file = arena_file(&dir);
	let daemon = start_daemon_for(dir, &file);
	tokio::time::sleep(SETTLE).await;

	let (plugin, receipt, a) = join_arena(&daemon).await;

	assert_eq!(receipt["toStudio"], 2, "A and Z: {receipt}");
	assert_eq!(receipt["savedFromStudio"], 1, "receipt: {receipt}");
	assert_eq!(receipt["leftInStudio"], 1, "receipt: {receipt}");

	// The shared files are exactly what they were
	let mut files: Vec<_> = fs::read_dir(daemon.root.join("src/SSS"))
		.unwrap()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.collect();
	files.sort();
	assert_eq!(files, ["A.luau", "Z.luau"]);
	assert_eq!(fs::read_to_string(a_file(&daemon)).unwrap(), SHARED_A);

	// Its own map went to its own folder, the lobby's is untouched
	assert!(daemon.root.join("places/arena/Workspace/ArenaMap.luau").is_file());
	assert_eq!(
		fs::read_to_string(daemon.root.join("src/Workspace/Lobby.luau")).unwrap(),
		LOBBY_MAP
	);
	assert!(!daemon.root.join("src/Workspace/ArenaMap.luau").exists());

	assert!(wait_for_source(&plugin, SHARED_A).await, "A never reached the arena");
	assert!(received(&plugin, "updates")
		.iter()
		.any(|update| update["id"] == a.as_str()));
	assert!(
		!received(&plugin, "removals").contains(&json!(STUDIO_ONLY_REF)),
		"what only the arena has is left alone"
	);

	// The arena's version of A is kept, pinned, in the arena's own state
	let state = daemon.root.join(".wsync-backups/places/arena");
	let index: Value = serde_json::from_str(&fs::read_to_string(state.join("backlog/index.json")).unwrap()).unwrap();

	assert_eq!(index.as_array().unwrap().len(), 1, "index: {index}");
	assert_eq!(index[0]["path"], "src/SSS/A.luau");
	assert_eq!(index[0]["reason"], "place-joined");
	assert_eq!(index[0]["pinned"], true);

	let saved = state
		.join("backlog")
		.join(index[0]["id"].as_str().unwrap())
		.join("src/SSS/A.luau");
	assert_eq!(fs::read_to_string(saved).unwrap(), OLD_A);
	assert!(state.join("sync-base.json").is_file());
	assert!(
		!daemon.root.join(".wsync-backups/sync-base.json").exists(),
		"the main place's state is not this place's"
	);
}

#[tokio::test]
async fn a_first_connect_that_cannot_save_the_old_scripts_applies_nothing() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let file = arena_file(&dir);
	let daemon = start_daemon_for(dir, &file);
	tokio::time::sleep(SETTLE).await;

	// No plugin to read the scripts from
	let a = child_ref_in(&daemon, "ServerScriptService", "A").await.unwrap();
	let (status, refused) = compare_raw(
		&daemon,
		ARENA_PLACE,
		json!([entry("update", &a, "ServerScriptService/A", Some(OLD_A))]),
	)
	.await;

	assert_eq!(status, 502, "refused: {refused}");
	assert_eq!(refused["ok"], false);
	assert_eq!(fs::read_to_string(a_file(&daemon)).unwrap(), SHARED_A);
	assert!(!daemon.root.join(".wsync-backups/places/arena/sync-base.json").exists());
}

#[tokio::test]
async fn a_place_closed_without_saving_does_not_undo_the_fix() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let file = arena_file(&dir);
	let root = dir.path().to_str().unwrap().to_owned();
	let daemon = start_daemon_for(dir, &file);
	tokio::time::sleep(SETTLE).await;

	let (plugin, ..) = join_arena(&daemon).await;
	assert!(wait_for_source(&plugin, SHARED_A).await);
	tokio::time::sleep(RECORDED).await;

	// A fix arrives while the arena is open, then Studio closes unsaved
	fs::write(a_file(&daemon), FIXED_A).unwrap();
	assert!(wait_for_source(&plugin, FIXED_A).await, "the live fix never arrived");
	tokio::time::sleep(RECORDED).await;

	let list = cli_json(&sandbox.run(&["place", "--project", &root, "--raw"]));
	assert_eq!(list["places"][1]["outdated"], json!([]), "list: {list}");

	plugin.abort();
	tokio::time::sleep(SETTLE).await;
	let dir = stop(daemon).await;
	let daemon = start_daemon_for(dir, &file);
	tokio::time::sleep(SETTLE).await;

	// Once back at what it had before it ever connected, once at the state
	// between the two
	for reopened_at in [OLD_A, SHARED_A] {
		let a = child_ref_in(&daemon, "ServerScriptService", "A").await.unwrap();
		let plugin = studio(&daemon, &[("ServerScriptService", &a, "A", reopened_at)]).await;

		let receipt = compare(
			&daemon,
			ARENA_PLACE,
			json!([entry("update", &a, "ServerScriptService/A", Some(reopened_at))]),
		)
		.await;

		assert_eq!(receipt["threeWay"], true, "receipt: {receipt}");
		assert_eq!(receipt["toStudio"], 1, "receipt: {receipt}");
		assert_eq!(
			fs::read_to_string(a_file(&daemon)).unwrap(),
			FIXED_A,
			"the unsaved place rolled the shared fix back"
		);
		assert!(wait_for_source(&plugin, FIXED_A).await);

		plugin.abort();
		tokio::time::sleep(SETTLE).await;
	}
}

#[tokio::test]
async fn a_fix_reaches_every_open_place_and_waits_for_closed_ones() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let file = arena_file(&dir);
	let root = dir.path().to_str().unwrap().to_owned();

	let lobby = start_daemon_in(dir);
	let arena = start_daemon_for(spare_dir(), &file);
	tokio::time::sleep(SETTLE).await;

	let lobby_a = child_ref_in(&lobby, "ServerScriptService", "A").await.unwrap();
	let lobby_studio = studio(&lobby, &[("ServerScriptService", &lobby_a, "A", SHARED_A)]).await;
	compare(&lobby, LOBBY_PLACE, json!([])).await;

	let (arena_studio, _, arena_a) = join_arena(&arena).await;
	assert!(wait_for_source(&arena_studio, SHARED_A).await);
	tokio::time::sleep(RECORDED).await;

	assert!(
		received(&lobby_studio, "removals").is_empty() && received(&lobby_studio, "updates").is_empty(),
		"the arena joining changed the open lobby"
	);

	// Both open: one edit on disk reaches both
	fs::write(a_file(&lobby), FIXED_A).unwrap();
	assert!(
		wait_for_source(&lobby_studio, FIXED_A).await,
		"the lobby missed the fix"
	);
	assert!(
		wait_for_source(&arena_studio, FIXED_A).await,
		"the arena missed the fix"
	);

	// An edit made in the lobby's Studio reaches the arena
	let from_studio = "return \"a fixed again, in Studio\"\n";
	tokio::time::sleep(Duration::from_secs(1)).await;
	lobby_studio.send(&json!({
		"type": "push",
		"ops": {
			"additions": [],
			"updates": [{ "id": lobby_a, "properties": { "Source": { "String": from_studio } } }],
			"removals": [],
		},
	}));
	assert!(
		wait_for_source(&arena_studio, from_studio).await,
		"the lobby's Studio edit never reached the arena"
	);
	tokio::time::sleep(RECORDED).await;

	// The arena closes; the next fix waits for it
	arena_studio.abort();
	tokio::time::sleep(SETTLE).await;
	fs::write(a_file(&lobby), FIXED_A).unwrap();
	tokio::time::sleep(RECORDED).await;

	let list = cli_json(&sandbox.run(&["place", "--project", &root, "--raw"]));
	assert_eq!(list["places"][0]["outdated"], json!([]), "list: {list}");
	assert_eq!(
		list["places"][1]["outdated"],
		json!(["ServerScriptService/A"]),
		"list: {list}"
	);

	let reopened = studio(&arena, &[("ServerScriptService", &arena_a, "A", from_studio)]).await;
	let receipt = compare(
		&arena,
		ARENA_PLACE,
		json!([entry("update", &arena_a, "ServerScriptService/A", Some(from_studio))]),
	)
	.await;

	assert_eq!(receipt["toStudio"], 1, "receipt: {receipt}");
	assert_eq!(fs::read_to_string(a_file(&lobby)).unwrap(), FIXED_A);
	assert!(wait_for_source(&reopened, FIXED_A).await);
}

#[tokio::test]
async fn a_place_rewriting_a_shared_root_only_sends_the_others_what_changed() {
	let sandbox = CliSandbox::new();
	let dir = game(&sandbox);
	let file = arena_file(&dir);

	let lobby = start_daemon_in(dir);
	let arena = start_daemon_for(spare_dir(), &file);
	tokio::time::sleep(SETTLE).await;

	let lobby_a = child_ref_in(&lobby, "ServerScriptService", "A").await.unwrap();
	let lobby_studio = studio(&lobby, &[("ServerScriptService", &lobby_a, "A", SHARED_A)]).await;
	compare(&lobby, LOBBY_PLACE, json!([])).await;
	compare(&arena, ARENA_PLACE, json!([])).await;
	tokio::time::sleep(SETTLE).await;

	// The arena reconnects with a real offline edit: its daemon swaps the whole
	// shared folder under the lobby's daemon
	let a = child_ref_in(&arena, "ServerScriptService", "A").await.unwrap();
	let z = child_ref_in(&arena, "ServerScriptService", "Z").await.unwrap();
	let edited = "return \"a edited in the arena\"\n";

	let _arena_studio = studio(
		&arena,
		&[
			("ServerScriptService", &a, "A", edited),
			("ServerScriptService", &z, "Z", "return \"z\"\n"),
		],
	)
	.await;

	compare(
		&arena,
		ARENA_PLACE,
		json!([entry("update", &a, "ServerScriptService/A", Some(edited))]),
	)
	.await;

	assert_eq!(fs::read_to_string(a_file(&lobby)).unwrap(), edited);
	assert!(
		wait_for_source(&lobby_studio, edited).await,
		"the arena's edit never reached the lobby"
	);
	tokio::time::sleep(Duration::from_secs(2)).await;

	assert!(
		received(&lobby_studio, "removals").is_empty(),
		"the folder swap reached the lobby as deletions: {:?}",
		received(&lobby_studio, "removals")
	);
	assert!(
		received(&lobby_studio, "additions").is_empty(),
		"and as re-creations: {:?}",
		received(&lobby_studio, "additions")
	);

	// The lobby's daemon still sees later edits in the swapped folder
	fs::write(a_file(&lobby), FIXED_A).unwrap();
	assert!(
		wait_for_source(&lobby_studio, FIXED_A).await,
		"the lobby's watcher lost the folder"
	);
}

#[tokio::test]
async fn a_place_the_project_does_not_list_applies_nothing() {
	let sandbox = CliSandbox::new();
	let lobby = start_daemon_in(game(&sandbox));
	tokio::time::sleep(SETTLE).await;

	let a = child_ref_in(&lobby, "ServerScriptService", "A").await.unwrap();
	let _studio = studio(&lobby, &[("ServerScriptService", &a, "A", OLD_A)]).await;

	let (status, refused) = compare_raw(
		&lobby,
		ARENA_PLACE,
		json!([entry("update", &a, "ServerScriptService/A", Some(OLD_A))]),
	)
	.await;

	assert_eq!(status, 403, "refused: {refused}");
	assert!(refused["error"].as_str().unwrap().contains("wsync place add"));
	assert_eq!(fs::read_to_string(a_file(&lobby)).unwrap(), SHARED_A);
}
