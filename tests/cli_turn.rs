//! What stands between an agent and Studio's one playtest: it only starts when
//! Studio holds the code on disk, it can wait for a test that is running, and
//! nobody stops a test another session started without naming it. Plus the
//! forms of everyday commands agents reach for first.

mod common;

use serde_json::{json, Value};
use std::{
	fs,
	sync::{
		atomic::{AtomicBool, AtomicUsize, Ordering},
		Arc,
	},
	thread,
	time::Duration,
};

use common::{
	cli_json, cli_stderr, cli_stdout, journal_ops, spawn_cli_plugin, start_daemon_with_state_dir, CliAnswer,
	CliJournal, CliSandbox, TestDaemon,
};

const AGENT_ENV: [(&str, &str); 3] = [
	("T3CODE_THREAD_ID", ""),
	("CLAUDE_CODE_SESSION_ID", ""),
	("CODEX_THREAD_ID", ""),
];

/// A Studio that answers the sync check: every script as on disk unless
/// `stale`, and `duplicates` as its same-named siblings
struct Studio {
	stale: AtomicBool,
	duplicates: Value,
	/// Starts refused with "already active" before one is accepted
	busy: AtomicUsize,
	running: AtomicBool,
}

impl Studio {
	fn new() -> Self {
		Self {
			stale: AtomicBool::new(false),
			duplicates: json!([]),
			busy: AtomicUsize::new(0),
			running: AtomicBool::new(false),
		}
	}

	fn connect(self, daemon: &TestDaemon) -> (Arc<Self>, CliJournal) {
		let studio = Arc::new(self);
		let state = studio.clone();

		let journal = spawn_cli_plugin(
			daemon,
			"turn-plugin",
			Arc::new(move |op, args| match op {
				"sync_barrier" => CliAnswer::Value(json!({ "applied": true, "settled": true })),
				"verify_sources" => {
					let results: Vec<Value> = args["entries"]
						.as_array()
						.unwrap()
						.iter()
						.map(|entry| {
							json!({
								"ref": entry["ref"], "found": true, "tracked": true, "bytes": entry["bytes"],
								"match": !state.stale.load(Ordering::SeqCst),
							})
						})
						.collect();

					CliAnswer::Value(json!({ "results": results }))
				}
				"verify_tree" => CliAnswer::Value(json!({
					"scripts": [], "total": 0, "nodes": 1, "truncated": false, "missingRoots": [],
					"duplicates": state.duplicates,
				})),
				"playtest_start" => {
					if state.busy.load(Ordering::SeqCst) > 0 {
						state.busy.fetch_sub(1, Ordering::SeqCst);

						return CliAnswer::Failure("CONFLICT", "a playtest job is already active: other-job");
					}

					state.running.store(true, Ordering::SeqCst);
					CliAnswer::Value(json!({ "jobId": "job-1", "status": "starting" }))
				}
				"playtest_status" => {
					let status = if state.running.load(Ordering::SeqCst) {
						"running"
					} else {
						"idle"
					};

					CliAnswer::Value(json!({ "jobId": "job-1", "status": status, "jobStatus": status }))
				}
				"playtest_stop" => {
					state.running.store(false, Ordering::SeqCst);
					CliAnswer::Value(json!({ "jobId": "job-1" }))
				}
				_ => CliAnswer::Failure("UNKNOWN_OP", "not part of this fake"),
			}),
		);

		(studio, journal)
	}
}

struct Setup {
	sandbox: CliSandbox,
	daemon: TestDaemon,
}

impl Setup {
	fn new() -> Self {
		let setup = Self {
			sandbox: CliSandbox::new(),
			daemon: start_daemon_with_state_dir(),
		};

		thread::sleep(Duration::from_millis(600));
		setup
	}

	/// Runs a playtest command as the agent session `owner`
	fn playtest(&self, owner: &str, args: &[&str]) -> std::process::Output {
		let root = self.daemon.root.to_string_lossy().into_owned();
		let port = self.daemon.port.to_string();
		let mut full = vec!["playtest"];

		full.extend(args);
		full.extend(["--project", &root, "--port", &port]);

		let mut envs = AGENT_ENV.to_vec();
		envs.push(("WSYNC_OWNER", owner));

		self.sandbox.run_with_envs(&full, &envs)
	}
}

#[test]
fn a_playtest_of_other_code_than_on_disk_does_not_start() {
	let setup = Setup::new();
	let (studio, journal) = Studio::new().connect(&setup.daemon);

	studio.stale.store(true, Ordering::SeqCst);

	let refused = setup.playtest("a", &["start"]);
	let stderr = cli_stderr(&refused);

	assert!(!refused.status.success());
	assert!(stderr.contains("differs from disk in Studio"), "{stderr}");
	assert!(stderr.contains("--skip-sync-check"), "{stderr}");
	assert!(!journal_ops(&journal).contains(&"playtest_start".to_owned()));

	// A run reports it as its own outcome
	let script = setup.sandbox.work.path().join("check.luau");
	fs::write(&script, "return 1").unwrap();
	let run = setup.playtest("a", &["run", "--script", script.to_str().unwrap(), "--raw"]);
	assert_eq!(run.status.code(), Some(5), "{}", cli_stderr(&run));
	assert_eq!(cli_json(&run)["kind"], "notSynced");

	let forced = setup.playtest("a", &["start", "--skip-sync-check"]);
	assert!(forced.status.success(), "{}", cli_stderr(&forced));
}

#[test]
fn two_copies_of_a_script_stop_a_playtest_and_two_folders_do_not() {
	for (class, starts) in [("ModuleScript", false), ("Folder", true)] {
		let setup = Setup::new();
		let mut studio = Studio::new();

		studio.duplicates = json!([{
			"parent": "ReplicatedStorage", "name": "Config", "count": 2, "classes": [class, class],
		}]);
		studio.connect(&setup.daemon);

		let output = setup.playtest("a", &["start"]);

		assert_eq!(output.status.success(), starts, "{class}: {}", cli_stderr(&output));
		assert_eq!(
			cli_stderr(&output).contains("2 copies of ReplicatedStorage/Config"),
			!starts
		);
	}
}

#[test]
fn a_start_waits_for_its_turn_only_when_asked_to() {
	let setup = Setup::new();
	let studio = Studio::new();
	studio.busy.store(2, Ordering::SeqCst);
	let (studio, journal) = studio.connect(&setup.daemon);

	let refused = setup.playtest("a", &["start"]);
	assert!(!refused.status.success());
	assert!(cli_stderr(&refused).contains("--queue"), "{}", cli_stderr(&refused));

	let queued = setup.playtest("a", &["start", "--queue", "30"]);
	assert!(queued.status.success(), "{}", cli_stderr(&queued));
	assert_eq!(studio.busy.load(Ordering::SeqCst), 0);
	assert_eq!(
		journal_ops(&journal)
			.iter()
			.filter(|op| *op == "playtest_start")
			.count(),
		3
	);
}

#[test]
fn a_playtest_is_only_stopped_by_another_session_on_purpose() {
	let setup = Setup::new();
	let (studio, _) = Studio::new().connect(&setup.daemon);

	assert!(setup.playtest("session-a", &["start"]).status.success());

	let refused = setup.playtest("session-b", &["stop"]);
	assert!(!refused.status.success());
	assert!(
		cli_stderr(&refused).contains("another session (session-a)"),
		"{}",
		cli_stderr(&refused)
	);
	assert!(studio.running.load(Ordering::SeqCst));

	// Its own session, a person without a session, or naming the job
	assert!(setup
		.playtest("session-b", &["stop", "--job", "job-1"])
		.status
		.success());
	assert!(setup.playtest("session-a", &["start"]).status.success());
	assert!(setup.playtest("session-a", &["stop"]).status.success());
	assert!(setup.playtest("session-a", &["start"]).status.success());
	assert!(setup.playtest("", &["stop"]).status.success());
	assert!(!studio.running.load(Ordering::SeqCst));
}

#[test]
fn the_forms_agents_try_first_parse() {
	let sandbox = CliSandbox::new();
	let ok = |args: &[&str]| {
		let stderr = cli_stderr(&sandbox.run(args));
		assert!(
			!stderr.contains("unexpected argument") && !stderr.contains("Usage:"),
			"{args:?}: {stderr}"
		);
	};

	let nowhere = sandbox.work.path().to_str().unwrap().to_owned();

	ok(&["lint", "src/A.luau", "src/B.luau", "--project", &nowhere]);
	ok(&["lint", "src/A.luau", "--scope-only", "--project", &nowhere, "--json"]);
	ok(&["lint", "src/A.luau", "--project", &nowhere, "--", "--formatter=gnu"]);
	ok(&["status", "--json", "--project", &nowhere]);
	ok(&[
		"playtest",
		"exec",
		"--context",
		"server",
		"--source",
		"return 1",
		"--timeout",
		"120",
		"--project",
		&nowhere,
	]);

	let help = cli_stdout(&sandbox.run(&["version", "--help"]));
	assert!(help.contains("--check"), "{help}");
}
