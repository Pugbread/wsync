//! Rojo scope (`project::Scope::Rojo`, the `rwsync` entry point): a team's
//! Rojo 7 repository served exactly the way Rojo serves it, so a commit made
//! from a WSync session is indistinguishable from a teammate's.
//!
//! Covers the projection of a team-shaped project file (`$className` beside
//! `$path`, Rojo's `.client` = `LocalScript`, `.lua` files), the connect
//! (disk wins every difference; what Studio loses is kept in the backlog, in
//! Rojo's own file forms), one-way sync (no Studio edit ever reaches disk),
//! repository hygiene (the project file and the team's tracked files are
//! never touched, WSync's own files are excluded from git locally), and
//! opt-in activation (a WSync project is refused; the global config cannot
//! switch Rojo scope on).
//!
//! The in-process daemons here run in Rojo scope: the switch is process-wide,
//! exactly as it is for an `rwsync` process. The activation tests drive the
//! binary instead, with their own environment.

mod common;

use serde_json::{json, Value};
use std::{collections::HashMap, fs, path::Path, process::Command, time::Duration};

use common::{
	get_json, post_json, snapshot_json, source_claims, spawn_fake_plugin, start_daemon_in, FakePlugin,
	FakePluginScript, TestDaemon,
};
use wsync::server::sync_base::source_hash;

const SETTLE: Duration = Duration::from_millis(600);

const PLACE: u64 = 7770001;
const GAME: u64 = 5550001;

/// The team's project file, verbatim in the shape of the real one: every
/// service carries `$className` *and* `$path`, which WSync's own scopes refuse
const PROJECT: &str = r#"{
  "name": "Team",
  "tree": {
    "$className": "DataModel",
    "ReplicatedFirst" : {
      "$className" : "ReplicatedFirst",
      "$ignoreUnknownInstances": true,
      "$path" : "src/ReplicatedFirst"
    },
    "ServerScriptService": {
      "$className": "ServerScriptService",
      "$ignoreUnknownInstances": true,
      "$path": "src/ServerScriptService"
    },
    "Workspace": {
      "$className": "Workspace",
      "$ignoreUnknownInstances": true,
      "$properties": {
        "StreamingEnabled": true
      }
    },
    "StarterPlayer": {
      "$className": "StarterPlayer",
      "StarterPlayerScripts": {
        "$className": "StarterPlayerScripts",
        "$ignoreUnknownInstances": true,
        "$path": "src/StarterPlayer/StarterPlayerScripts"
      },
      "$ignoreUnknownInstances": true
    }
  }
}
"#;

const PROVIDER_META: &str = "{\n    \"ignoreUnknownInstances\": true\n}";
const DISK_A: &str = "return \"a on disk\"\n";
const STUDIO_A: &str = "return \"a edited in Studio\"\n";
const STUDIO_X: &str = "return \"x exists only in Studio\"\n";

/// Minted ref for a script that exists only in the fake Studio
const STUDIO_X_REF: &str = "cccccccccccccccccccccccccccccc01";

fn rojo_scope() {
	std::env::set_var(wsync::project::ROJO_COMPAT_ENV, "1");
}

fn team_project(git: bool) -> TestDaemon {
	rojo_scope();

	let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
	fs::create_dir_all(base).unwrap();

	let dir = tempfile::Builder::new().prefix("wsync-rojo-").tempdir_in(base).unwrap();
	let root = dir.path();

	for (path, contents) in [
		("default.project.json", PROJECT),
		("src/ReplicatedFirst/Provider/init.client.luau", "print('provider')\n"),
		("src/ReplicatedFirst/Provider/init.meta.json", PROVIDER_META),
		("src/ServerScriptService/Startup.server.luau", "print('server')\n"),
		("src/ServerScriptService/Services/A.luau", DISK_A),
		("src/ServerScriptService/Services/C.luau", "return 'c'\n"),
		("src/ServerScriptService/Services/Legacy.lua", "return 'lua'\n"),
		("src/ServerScriptService/Services/Crlf.luau", "return 1\r\n"),
		("src/ServerScriptService/Services/Lib/init.luau", "return {}\n"),
		("src/ServerScriptService/Services/Lib/Child.luau", "return 'child'\n"),
		(
			"src/StarterPlayer/StarterPlayerScripts/Startup.client.luau",
			"print('client')\n",
		),
		("AGENTS.md", "# The team's own agent notes\n"),
	] {
		let path = root.join(path);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, contents).unwrap();
	}

	if git {
		let run = |args: &[&str]| {
			let status = Command::new("git")
				.arg("-C")
				.arg(root)
				.args(args)
				.env("GIT_AUTHOR_NAME", "t")
				.env("GIT_AUTHOR_EMAIL", "t@example.com")
				.env("GIT_COMMITTER_NAME", "t")
				.env("GIT_COMMITTER_EMAIL", "t@example.com")
				.status()
				.unwrap();

			assert!(status.success(), "git {args:?}");
		};

		run(&["init", "-q"]);
		run(&["add", "-A"]);
		run(&["commit", "-q", "-m", "team"]);
	}

	start_daemon_in(dir)
}

fn read(daemon: &TestDaemon, path: &str) -> String {
	fs::read_to_string(daemon.root.join(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// A node of the live snapshot by its instance path
fn node<'a>(snapshot: &'a Value, path: &str) -> &'a Value {
	let mut current = snapshot;

	for name in path.split('/') {
		current = current["children"]
			.as_array()
			.unwrap()
			.iter()
			.find(|child| child["name"] == name)
			.unwrap_or_else(|| panic!("no {name} in {path}"));
	}

	current
}

fn backlog(daemon: &TestDaemon) -> Vec<Value> {
	fs::read_to_string(daemon.root.join(".wsync-backups/backlog/index.json"))
		.ok()
		.map(|contents| serde_json::from_str(&contents).unwrap())
		.unwrap_or_default()
}

fn backlog_contents(daemon: &TestDaemon, entry: &Value) -> String {
	let path = daemon
		.root
		.join(".wsync-backups/backlog")
		.join(entry["id"].as_str().unwrap())
		.join(entry["path"].as_str().unwrap());

	fs::read_to_string(path).unwrap()
}

async fn compare(daemon: &TestDaemon, submission: &str, entries: Value) -> Value {
	let (status, receipt) = post_json(
		daemon,
		"/compare",
		&json!({
			"submissionId": submission,
			"chunkIndex": 0,
			"finalChunk": true,
			"restart": true,
			"place": { "placeId": PLACE, "gameId": GAME },
			"entries": entries,
		}),
	)
	.await;

	assert_eq!(status, 200, "receipt: {receipt}");
	assert_eq!(receipt["committed"], true, "receipt: {receipt}");

	receipt
}

async fn push(plugin: &FakePlugin, ops: Value) {
	let before = plugin
		.frames
		.lock()
		.unwrap()
		.iter()
		.filter(|frame| frame["type"] == "push-result")
		.count();

	plugin.send(&json!({ "type": "push", "ops": ops }));

	let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

	loop {
		let results = plugin
			.frames
			.lock()
			.unwrap()
			.iter()
			.filter(|frame| frame["type"] == "push-result")
			.count();

		if results > before {
			break;
		}

		assert!(tokio::time::Instant::now() < deadline, "no push-result");
		tokio::time::sleep(Duration::from_millis(25)).await;
	}

	tokio::time::sleep(SETTLE).await;
}

#[tokio::test]
async fn the_team_project_projects_exactly_as_rojo_builds_it() {
	let daemon = team_project(false);
	tokio::time::sleep(SETTLE).await;

	let (_, hello) = get_json(&daemon, "/hello").await;
	assert_eq!(hello["scope"], "rojo", "hello: {hello}");

	let snapshot = snapshot_json(&daemon).await;
	let class = |path: &str| node(&snapshot, path)["class"].as_str().unwrap().to_owned();

	// `$className` beside `$path`: the service class replaces Folder
	assert_eq!(class("ReplicatedFirst"), "ReplicatedFirst");
	assert_eq!(class("StarterPlayer/StarterPlayerScripts"), "StarterPlayerScripts");

	// Rojo's suffixes (emitLegacyScripts defaults on)
	assert_eq!(class("ReplicatedFirst/Provider"), "LocalScript", "init.client.luau");
	assert_eq!(class("StarterPlayer/StarterPlayerScripts/Startup"), "LocalScript");
	assert_eq!(class("ServerScriptService/Startup"), "Script");
	assert_eq!(class("ServerScriptService/Services"), "Folder");
	assert_eq!(class("ServerScriptService/Services/A"), "ModuleScript");
	assert_eq!(
		class("ServerScriptService/Services/Legacy"),
		"ModuleScript",
		".lua is read"
	);
	assert_eq!(class("ServerScriptService/Services/Lib"), "ModuleScript");

	// Daemon start wrote nothing the team tracks, and marked the workspace
	assert_eq!(read(&daemon, "default.project.json"), PROJECT);
	assert!(read(&daemon, "wsync.toml").contains("rojo_compat = true"));
}

#[tokio::test]
async fn a_first_connect_lets_disk_win_and_keeps_studios_copies() {
	let daemon = team_project(false);
	tokio::time::sleep(SETTLE).await;

	let snapshot = snapshot_json(&daemon).await;
	let a = node(&snapshot, "ServerScriptService/Services/A")["id"]
		.as_str()
		.unwrap()
		.to_owned();
	let c = node(&snapshot, "ServerScriptService/Services/C")["id"]
		.as_str()
		.unwrap()
		.to_owned();

	// Studio: A edited, C missing, X only in Studio (under a folder that does
	// not keep unknowns, so Rojo would delete it)
	let sources: HashMap<String, Vec<u8>> = HashMap::from([
		(a.clone(), STUDIO_A.as_bytes().to_vec()),
		(STUDIO_X_REF.to_owned(), STUDIO_X.as_bytes().to_vec()),
	]);

	let subtree = |reference: &str, name: &str| {
		json!({
			"id": reference, "name": name, "class": "ModuleScript", "properties": {}, "children": [],
			"sources": source_claims(&sources.iter().filter(|(key, _)| key.as_str() == reference).map(|(key, value)| (key.clone(), value.clone())).collect()),
		})
	};

	let plugin = spawn_fake_plugin(
		&daemon,
		"rojo-plugin",
		FakePluginScript {
			subtrees: HashMap::from([
				(a.clone(), subtree(&a, "A")),
				(STUDIO_X_REF.to_owned(), subtree(STUDIO_X_REF, "X")),
			]),
			sources: sources.clone(),
			..FakePluginScript::default()
		},
	)
	.await;

	let receipt = compare(
		&daemon,
		"sub-first",
		json!([
			{
				"ref": a, "change": "update", "class": "ModuleScript", "name": "A",
				"instancePath": "ServerScriptService/Services/A",
				"sourceSha256": source_hash(STUDIO_A),
			},
			{
				"ref": c, "change": "add", "class": "ModuleScript", "name": "C",
				"instancePath": "ServerScriptService/Services/C",
			},
			{
				"ref": STUDIO_X_REF, "change": "remove", "class": "ModuleScript", "name": "X",
				"instancePath": "ServerScriptService/Services/X",
				"sourceSha256": source_hash(STUDIO_X),
				"descendants": [],
			},
		]),
	)
	.await;

	// Disk wins all three, with no sync base at all
	assert_eq!(receipt["toStudio"], 3, "receipt: {receipt}");
	assert_eq!(receipt["toDisk"], 0, "receipt: {receipt}");
	assert_eq!(receipt["backlogged"], 2, "Studio's A and X are kept: {receipt}");

	// The repository is exactly as it was
	assert_eq!(read(&daemon, "src/ServerScriptService/Services/A.luau"), DISK_A);
	assert!(daemon.root.join("src/ServerScriptService/Services/C.luau").is_file());
	assert!(!daemon.root.join("src/ServerScriptService/Services/X.luau").exists());

	// What Studio lost is recoverable, at the path it would have on disk
	let entries = backlog(&daemon);
	let by_path: HashMap<String, &Value> = entries
		.iter()
		.map(|entry| (entry["path"].as_str().unwrap().to_owned(), entry))
		.collect();

	let kept_a = by_path
		.get("src/ServerScriptService/Services/A.luau")
		.unwrap_or_else(|| panic!("A is in the backlog: {entries:?}"));
	let kept_x = by_path
		.get("src/ServerScriptService/Services/X.luau")
		.unwrap_or_else(|| panic!("X is in the backlog: {entries:?}"));

	assert_eq!(kept_a["reason"], "studio-copy");
	assert_eq!(backlog_contents(&daemon, kept_a), STUDIO_A);
	assert_eq!(backlog_contents(&daemon, kept_x), STUDIO_X);

	// Studio receives disk's state: A's text, C created, X deleted
	plugin
		.wait_for(Duration::from_secs(10), |frame| {
			frame["type"] == "request" && frame["op"] == "transaction_finish"
		})
		.await
		.expect("the disk replay never finished");

	let frames = plugin.frames.lock().unwrap().clone();
	let syncs: Vec<&Value> = frames.iter().filter(|frame| frame["type"] == "sync").collect();

	assert!(syncs.iter().any(|frame| frame["updates"]
		.as_array()
		.is_some_and(|updates| updates.iter().any(|update| update["id"] == a.as_str()))));
	assert!(syncs.iter().any(|frame| frame["additions"]
		.as_array()
		.is_some_and(|additions| additions.iter().any(|addition| addition["name"] == "C"))));
	assert!(syncs.iter().any(|frame| frame["removals"]
		.as_array()
		.is_some_and(|removals| removals.iter().any(|removal| removal == STUDIO_X_REF))));

	assert_eq!(read(&daemon, "default.project.json"), PROJECT);
}

/// What `git status` shows for the team's next commit, apart from this test
/// harness's pinned daemon state dir (`state/`)
fn team_git_status(daemon: &TestDaemon) -> Vec<String> {
	let output = Command::new("git")
		.arg("-C")
		.arg(&daemon.root)
		.args(["status", "--porcelain", "--untracked-files=all"])
		.output()
		.unwrap();

	String::from_utf8_lossy(&output.stdout)
		.lines()
		.filter(|line| !line.starts_with("?? state/"))
		.map(str::to_owned)
		.collect()
}

#[tokio::test]
async fn studio_edits_never_reach_disk() {
	let daemon = team_project(true);
	tokio::time::sleep(SETTLE).await;

	let plugin = spawn_fake_plugin(&daemon, "rojo-plugin", FakePluginScript::default()).await;
	compare(&daemon, "sub-clean", json!([])).await;

	let snapshot = snapshot_json(&daemon).await;
	let id = |path: &str| node(&snapshot, path)["id"].as_str().unwrap().to_owned();
	let source = |text: &str| json!({ "String": text });

	// What a teammate's sync into a shared place, or an edit in Studio, looks
	// like to the daemon: additions, edits and deletions of synced scripts
	push(
		&plugin,
		json!({
			"additions": [
				{ "id": "dddddddddddddddddddddddddddddd01", "parent": id("ServerScriptService/Services"),
				  "name": "Hud", "class": "LocalScript", "meta": { "keepUnknowns": false },
				  "properties": { "Source": source("print('hud')\n") }, "children": [] },
			],
			"updates": [
				{ "id": id("ServerScriptService/Services/A"), "properties": { "Source": source("return 'from studio'\n") } },
				{ "id": id("ReplicatedFirst/Provider"), "name": "Renamed" },
			],
			"removals": [id("ServerScriptService/Services/C"), id("ServerScriptService/Services/Lib")],
		}),
	)
	.await;

	let result = plugin
		.frames
		.lock()
		.unwrap()
		.iter()
		.rev()
		.find(|frame| frame["type"] == "push-result")
		.cloned()
		.unwrap();

	assert_eq!(result["applied"], 0, "push-result: {result}");
	assert_eq!(result["skipped"], 5, "push-result: {result}");
	assert_eq!(
		team_git_status(&daemon),
		Vec::<String>::new(),
		"nothing on disk changed"
	);
	assert_eq!(read(&daemon, "src/ServerScriptService/Services/A.luau"), DISK_A);
}

#[tokio::test]
async fn studio_copies_are_kept_in_rojos_own_file_forms() {
	let daemon = team_project(true);
	tokio::time::sleep(SETTLE).await;

	// Studio-only scripts a Rojo connect deletes: a LocalScript, a Script with
	// RunContext Client, and one whose name Rojo cannot turn into a file
	let studio_only = [
		(
			"eeeeeeeeeeeeeeeeeeeeeeeeeeeeee01",
			"Hud",
			"LocalScript",
			json!({}),
			"print('hud')\n",
		),
		(
			"eeeeeeeeeeeeeeeeeeeeeeeeeeeeee02",
			"Fx",
			"Script",
			json!({ "RunContext": { "Enum": 2 } }),
			"print('fx')\n",
		),
		(
			"eeeeeeeeeeeeeeeeeeeeeeeeeeeeee03",
			"Bad?",
			"ModuleScript",
			json!({}),
			"return 0\n",
		),
	];

	let sources: HashMap<String, Vec<u8>> = studio_only
		.iter()
		.map(|(reference, _, _, _, source)| (reference.to_string(), source.as_bytes().to_vec()))
		.collect();

	let subtrees: HashMap<String, Value> = studio_only
		.iter()
		.map(|(reference, name, class, properties, _)| {
			let claims: HashMap<String, Vec<u8>> = sources
				.iter()
				.filter(|(key, _)| key.as_str() == *reference)
				.map(|(key, value)| (key.clone(), value.clone()))
				.collect();

			(
				reference.to_string(),
				json!({
					"id": reference, "name": name, "class": class, "properties": properties, "children": [],
					"sources": source_claims(&claims),
				}),
			)
		})
		.collect();

	let _plugin = spawn_fake_plugin(
		&daemon,
		"rojo-plugin",
		FakePluginScript {
			subtrees,
			sources: sources.clone(),
			..FakePluginScript::default()
		},
	)
	.await;

	let entries: Vec<Value> = studio_only
		.iter()
		.map(|(reference, name, class, _, source)| {
			json!({
				"ref": reference, "change": "remove", "class": class, "name": name,
				"instancePath": format!("ServerScriptService/Services/{name}"),
				"sourceSha256": source_hash(source),
				"descendants": [],
			})
		})
		.collect();

	let receipt = compare(&daemon, "sub-forms", Value::Array(entries)).await;

	assert_eq!(receipt["toStudio"], 3, "all three are removed from Studio: {receipt}");
	assert_eq!(
		team_git_status(&daemon),
		Vec::<String>::new(),
		"the repository is untouched"
	);

	let kept: HashMap<String, String> = backlog(&daemon)
		.iter()
		.map(|entry| {
			(
				entry["path"].as_str().unwrap().to_owned(),
				backlog_contents(&daemon, entry),
			)
		})
		.collect();

	let services = "src/ServerScriptService/Services";

	assert_eq!(
		kept.get(&format!("{services}/Hud.client.luau")).map(String::as_str),
		Some("print('hud')\n")
	);
	assert_eq!(
		kept.get(&format!("{services}/Fx.server.luau")).map(String::as_str),
		Some("print('fx')\n")
	);
	assert_eq!(
		kept.get(&format!("{services}/Fx.meta.json")).map(String::as_str),
		Some("{\n  \"properties\": {\n    \"RunContext\": \"Client\"\n  }\n}\n")
	);
	assert_eq!(kept.len(), 3, "no WSync-only forms, no sanitized name: {kept:?}");
}

#[test]
fn rojo_mode_refuses_a_wsync_project() {
	let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
	fs::create_dir_all(base).unwrap();

	let dir = tempfile::Builder::new().prefix("wsync-own-").tempdir_in(base).unwrap();

	fs::write(
		dir.path().join("default.project.json"),
		r#"{"name":"mine","scope":"code","tree":{"$className":"DataModel","ServerScriptService":{"$path":"src"}}}"#,
	)
	.unwrap();
	fs::create_dir_all(dir.path().join("src")).unwrap();
	fs::write(dir.path().join("src/Main.server.luau"), "print(1)\n").unwrap();

	let output = Command::new(env!("CARGO_BIN_EXE_wsync"))
		.args(["sourcemap", "--project"])
		.arg(dir.path())
		.env(wsync::project::ROJO_COMPAT_ENV, "1")
		.env("WSYNC_STATE_DIR", dir.path().join("state"))
		.output()
		.unwrap();

	let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

	assert!(!output.status.success(), "Rojo mode must refuse a WSync project");
	assert!(stderr.contains("is a WSync project"), "{stderr}");
	assert!(!dir.path().join("wsync.toml").exists(), "nothing was written into it");
	assert!(!dir.path().join("sourcemap.json").exists());
}

#[test]
fn the_global_config_cannot_turn_rojo_mode_on() {
	let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
	fs::create_dir_all(base).unwrap();

	let home = tempfile::Builder::new().prefix("wsync-home-").tempdir_in(base).unwrap();
	let dir = tempfile::Builder::new()
		.prefix("wsync-plain-")
		.tempdir_in(base)
		.unwrap();

	fs::create_dir_all(home.path().join(".wsync")).unwrap();
	fs::write(
		home.path().join(".wsync/config.toml"),
		"rojo_compat = true\ncheck_updates = false\ninstall_plugin = false\n",
	)
	.unwrap();

	// No `scope` field, so only the switch decides how `.client` reads
	fs::write(
		dir.path().join("default.project.json"),
		r#"{"name":"plain","tree":{"$className":"DataModel","ReplicatedFirst":{"$path":"src"}}}"#,
	)
	.unwrap();
	fs::create_dir_all(dir.path().join("src")).unwrap();
	fs::write(dir.path().join("src/Boot.client.luau"), "print(1)\n").unwrap();

	let sourcemap = dir.path().join("sourcemap.json");

	let output = Command::new(env!("CARGO_BIN_EXE_wsync"))
		.args(["sourcemap", "--project"])
		.arg(dir.path())
		.arg("--output")
		.arg(&sourcemap)
		.env_remove(wsync::project::ROJO_COMPAT_ENV)
		.env("HOME", home.path())
		.env("WSYNC_STATE_DIR", dir.path().join("state"))
		.output()
		.unwrap();

	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

	let map: Value = serde_json::from_str(&fs::read_to_string(&sourcemap).unwrap()).unwrap();
	let boot = node(&map, "ReplicatedFirst/Boot");

	assert_eq!(
		boot["className"], "Script",
		"WSync's own `.client` (a RunContext Client Script), not Rojo's LocalScript: {map}"
	);
}

#[tokio::test]
async fn wsyncs_own_files_never_reach_the_teams_git() {
	let daemon = team_project(true);
	tokio::time::sleep(SETTLE).await;

	let exclude = read(&daemon, ".git/info/exclude");

	for pattern in ["wsync.toml", "wsync.md", ".wsync-backups/"] {
		assert!(
			exclude.lines().any(|line| line == pattern),
			"{pattern} is excluded: {exclude}"
		);
	}

	// The agent docs skip what the team tracks and keep the rest local. Run
	// as `rwsync` would: through the binary, in Rojo scope
	let output = Command::new(env!("CARGO_BIN_EXE_wsync"))
		.args(["refresh", "--raw", "--project"])
		.arg(&daemon.root)
		.env(wsync::project::ROJO_COMPAT_ENV, "1")
		.env("WSYNC_STATE_DIR", daemon.root.join("state"))
		.output()
		.unwrap();

	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

	let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

	assert!(
		stdout.contains("AGENTS.md") && stdout.contains("tracked by the team"),
		"AGENTS.md is skipped: {stdout}"
	);
	assert_eq!(read(&daemon, "AGENTS.md"), "# The team's own agent notes\n");
	assert!(
		read(&daemon, "wsync.md").contains("rwsync "),
		"agents are told to run rwsync"
	);

	// Nothing WSync wrote shows up for the team's next commit
	assert_eq!(team_git_status(&daemon), Vec::<String>::new());
}

/// A daemon process this test started; stopped when dropped, so a failed
/// assertion never leaves it running on the machine
struct RojoDaemon {
	child: std::process::Child,
	port: u16,
}

impl Drop for RojoDaemon {
	fn drop(&mut self) {
		// Its records and state live in the test's own temp dir
		self.child.kill().ok();
		self.child.wait().ok();
	}
}

/// Starts `wsync daemon start --raw` in Rojo scope
fn spawn_rojo_daemon(dir: &Path, extra: &[&str]) -> RojoDaemon {
	use std::io::{BufRead, BufReader};

	let mut child = Command::new(env!("CARGO_BIN_EXE_wsync"))
		.args(["daemon", "start", "--raw", "--project"])
		.arg(dir)
		.args(extra)
		.env(wsync::project::ROJO_COMPAT_ENV, "1")
		.env("WSYNC_STATE_DIR", dir.join("state"))
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::null())
		.spawn()
		.unwrap();

	let mut line = String::new();
	BufReader::new(child.stdout.as_mut().unwrap())
		.read_line(&mut line)
		.unwrap();

	let port = serde_json::from_str::<Value>(&line)
		.ok()
		.and_then(|ready| ready["port"].as_u64())
		.map(|port| port as u16);

	match port {
		Some(port) => RojoDaemon { child, port },
		None => {
			child.kill().ok();
			child.wait().ok();
			panic!("the daemon did not start: {line}");
		}
	}
}

#[tokio::test]
async fn the_game_a_checkout_serves_is_recorded_locally() {
	let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
	fs::create_dir_all(base).unwrap();

	let dir = tempfile::Builder::new()
		.prefix("wsync-rojo-game-")
		.tempdir_in(base)
		.unwrap();
	let root = dir.path().canonicalize().unwrap();

	fs::write(root.join("default.project.json"), PROJECT).unwrap();

	for path in [
		"src/ReplicatedFirst",
		"src/ServerScriptService",
		"src/StarterPlayer/StarterPlayerScripts",
	] {
		fs::create_dir_all(root.join(path)).unwrap();
	}

	let hello = |port: u16| async move {
		reqwest::get(format!("http://localhost:{port}/hello"))
			.await
			.unwrap()
			.json::<Value>()
			.await
			.unwrap()
	};

	let daemon = spawn_rojo_daemon(&root, &["--game-id", "7633926880"]);
	assert_eq!(
		hello(daemon.port).await["gameId"],
		7633926880u64,
		"the plugin can match the game"
	);
	drop(daemon);

	assert_eq!(fs::read_to_string(root.join("default.project.json")).unwrap(), PROJECT);
	assert!(fs::read_to_string(root.join("wsync.toml"))
		.unwrap()
		.lines()
		.any(|line| line == "rojo_game_id = 7633926880"));

	// The claim outlives the flag
	let daemon = spawn_rojo_daemon(&root, &[]);
	assert_eq!(hello(daemon.port).await["gameId"], 7633926880u64);
	drop(daemon);
}
