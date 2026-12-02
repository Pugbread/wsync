//! Taking Studio's one playtest: the sync check in front of it, waiting for a
//! test that is already running, and who started it.
//!
//! A playtest runs whatever Studio holds. When that is not what is on disk, the
//! test is of code nobody is looking at, and the failure gets hunted in files
//! that are fine — so a start refuses instead. And Studio runs one test at a
//! time while several agents work on one project, so a start can wait its turn,
//! and nobody stops a test they did not start by accident.

use anyhow::{bail, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	env, fs,
	path::PathBuf,
	thread,
	time::{Duration, Instant},
};

use super::sync;
use crate::{
	cli::client::{Client, Envelope},
	daemon, util, wsync_info,
};

const QUEUE_POLL: Duration = Duration::from_secs(2);

/// Who is asking: an explicit label, else the agent session the command runs in
const OWNER_ENV: [&str; 4] = [
	"WSYNC_OWNER",
	"T3CODE_THREAD_ID",
	"CLAUDE_CODE_SESSION_ID",
	"CODEX_THREAD_ID",
];

#[derive(Args, Debug, Clone, Default)]
pub struct Turn {
	/// Wait up to this many seconds for a playtest that is already running
	#[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=3600))]
	pub queue: Option<u64>,

	/// Start even when Studio does not hold the scripts that are on disk
	#[arg(long = "skip-sync-check")]
	pub skip_sync_check: bool,
}

/// Why a playtest was not even attempted
pub enum Refusal {
	/// Studio and disk disagree; the text says where
	NotSynced(String),
	Failed(anyhow::Error),
}

impl From<anyhow::Error> for Refusal {
	fn from(error: anyhow::Error) -> Self {
		Self::Failed(error)
	}
}

impl Refusal {
	pub fn into_error(self) -> anyhow::Error {
		match self {
			Self::NotSynced(reason) => anyhow::anyhow!(reason),
			Self::Failed(error) => error,
		}
	}
}

impl Turn {
	/// Runs a start op once Studio matches disk and, with `--queue`, once no
	/// other playtest is running
	pub fn start(
		&self,
		client: &Client,
		op: &str,
		args: &Value,
		timeout_ms: u64,
		quiet: bool,
	) -> Result<Envelope, Refusal> {
		let deadline = self.queue.map(|seconds| Instant::now() + Duration::from_secs(seconds));
		let mut announced = false;

		loop {
			if !self.skip_sync_check {
				if let Some(reason) = sync::playtest_hazard(client)? {
					return Err(Refusal::NotSynced(reason));
				}
			}

			let envelope = client.request_with_timeout(op, args.clone(), timeout_ms)?;

			if envelope.ok {
				if let Some(job) = envelope.value.get("jobId").and_then(Value::as_str) {
					remember(client, job);
				}

				return Ok(envelope);
			}

			let busy = envelope.error_message().contains("already active");
			let waiting = deadline.is_some_and(|deadline| Instant::now() < deadline);

			if !busy || !waiting {
				return Ok(envelope);
			}

			if !announced && !quiet {
				wsync_info!("Waiting for the running playtest{}", describe_owner(client));
				announced = true;
			}

			while deadline.is_some_and(|deadline| Instant::now() < deadline) && is_active(client)? {
				thread::sleep(QUEUE_POLL);
			}

			// A test that just ended may still be draining; never spin on it
			thread::sleep(QUEUE_POLL.min(Duration::from_millis(500)));
		}
	}
}

fn is_active(client: &Client) -> Result<bool> {
	let status = client.request("playtest_status", json!({}))?;

	Ok(status.ok
		&& matches!(
			status.value.get("status").and_then(Value::as_str),
			Some("starting" | "running" | "stopping")
		))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Owner {
	job_id: String,
	owner: String,
	started_at: u64,
}

fn me() -> Option<String> {
	OWNER_ENV
		.iter()
		.find_map(|name| env::var(name).ok().filter(|value| !value.trim().is_empty()))
}

fn owner_file(client: &Client) -> Option<PathBuf> {
	let state_dir = daemon::state_dir(None).ok()?;

	Some(
		state_dir
			.join("playtests")
			.join(format!("{}.json", daemon::project_key(&client.hello.canonical_project))),
	)
}

/// Best-effort: without it a test simply has no known owner
fn remember(client: &Client, job: &str) {
	let Some(file) = owner_file(client) else {
		return;
	};

	let Some(owner) = me() else {
		fs::remove_file(file).ok();
		return;
	};

	let record = Owner {
		job_id: job.to_owned(),
		owner,
		started_at: daemon::unix_now(),
	};

	if let (Some(parent), Ok(text)) = (file.parent(), serde_json::to_vec(&record)) {
		fs::create_dir_all(parent).ok();
		fs::write(&file, text).ok();
	}
}

fn recorded(client: &Client) -> Option<Owner> {
	serde_json::from_str(&fs::read_to_string(owner_file(client)?).ok()?).ok()
}

/// ` started by …, 3 min ago`, or nothing when nobody is on record
pub fn describe_owner(client: &Client) -> String {
	match recorded(client) {
		Some(record) => {
			let who = if me().as_deref() == Some(record.owner.as_str()) {
				"this session".to_owned()
			} else {
				format!("another session ({})", util::shorten(&record.owner, 12))
			};

			format!(
				" started by {who}, {} min ago",
				daemon::unix_now().saturating_sub(record.started_at) / 60
			)
		}
		None => String::new(),
	}
}

/// Refuses to stop a running test another session is known to have started
pub fn check_stop(client: &Client) -> Result<()> {
	let (Some(record), Some(me)) = (recorded(client), me()) else {
		return Ok(());
	};

	if record.owner == me {
		return Ok(());
	}

	let status = client.request("playtest_status", json!({}))?;
	let running = status.ok
		&& status.value.get("jobId").and_then(Value::as_str) == Some(record.job_id.as_str())
		&& matches!(
			status.value.get("status").and_then(Value::as_str),
			Some("starting" | "running")
		);

	if running {
		bail!(
			"this playtest was{}. Wait for it (`wsync playtest start --queue 600`), or stop it anyway with \
			 `wsync playtest stop --job {}`",
			describe_owner(client),
			record.job_id
		);
	}

	Ok(())
}
