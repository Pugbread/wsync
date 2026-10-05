//! Which Studio processes a capture file can come from.
//!
//! Every Studio on the machine writes its `CaptureService` screenshots and
//! clips into the one shared `tmp-capture-storage` directory, so "a new file
//! appeared" says nothing about whose file it is. The engine names each file
//! `wob-<writer pid><6-digit sequence>` (`wob-15647003205` is pid 15647, frame
//! 3205), so a file can be attributed once we know which processes are ours:
//!
//! * the Studio hosting the plugin. The daemon reports the address the
//!   plugin's socket connected from, and the process owning that end of the
//!   socket is Studio. A daemon that predates the report falls back to the one
//!   Studio holding a connection to the daemon's port, and refuses to guess
//!   between several: every Studio's plugin probes the whole discovery range,
//!   so another project's Studio can be connected to this port too;
//! * the test server and clients that Studio launches for a multiplayer
//!   playtest, which write their files under their own pids. They carry
//!   `-editpid <studio pid>`. `-parentPid` is not enough on its own: a client's
//!   names the test *server*, and a Studio opened from another Studio's start
//!   page carries one pointing at that Studio.
//!
//! Unix answers through `lsof` and `ps`. Windows cannot attribute files yet and
//! keeps accepting any writer, as before attribution existed.

use anyhow::{anyhow, bail, Context, Result};
use log::debug;
use serde_json::Value;
use std::{
	collections::{BTreeSet, HashSet},
	ffi::OsStr,
	fmt,
	io::{ErrorKind, Read},
	net::SocketAddr,
	process::{Command, Stdio},
	thread,
	time::{Duration, Instant},
};

use crate::cli::client::Client;

/// Digits in the frame sequence that ends every capture file name
const SEQUENCE_DIGITS: usize = 6;

/// `lsof` lives in `/usr/sbin`, which a trimmed `PATH` can leave out
const LSOF: &[&str] = &["lsof", "/usr/sbin/lsof", "/usr/bin/lsof"];

/// Both tools answer in tens of milliseconds; the deadline only guards against
/// `lsof` stalling on a wedged file system
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// The Studio behind one daemon's plugin connection and the playtest processes
/// it has launched: the writers whose capture files are ours
pub(crate) struct StudioProcesses {
	/// The edit Studio hosting the plugin. `None` where this platform cannot
	/// map a socket to a process, which accepts every file as before
	studio: Option<u32>,
	/// The Studio plus the test servers and clients found to belong to it
	ours: HashSet<u32>,
	/// Writers already found to be other processes, so a Studio writing frames
	/// quickly costs one process listing rather than one per frame
	foreign: HashSet<u32>,
}

impl StudioProcesses {
	/// Finds the Studio whose plugin is connected to `client`'s daemon
	pub(crate) fn behind(client: &Client) -> Result<Self> {
		if cfg!(windows) {
			debug!("Capture files cannot be attributed to a Studio process on this platform; accepting any writer");

			return Ok(Self {
				studio: None,
				ours: HashSet::new(),
				foreign: HashSet::new(),
			});
		}

		let studio = plugin_studio(client)?;

		debug!("Capture files are attributed to Studio pid {studio}");

		Ok(Self {
			studio: Some(studio),
			ours: HashSet::from([studio]),
			foreign: HashSet::new(),
		})
	}

	/// Whether the capture file `name` was written by one of our processes. A
	/// writer seen for the first time may be a test client our Studio launched
	/// since the last look, so it costs one fresh process listing
	pub(crate) fn wrote(&mut self, name: &OsStr) -> bool {
		let Some(studio) = self.studio else {
			return true;
		};

		let Some(writer) = name.to_str().and_then(writer_pid) else {
			return false;
		};

		if self.ours.contains(&writer) {
			return true;
		}

		if self.foreign.contains(&writer) {
			return false;
		}

		match studio_processes() {
			Ok(processes) => self.ours = test_session(studio, &self.ours, &processes),
			// Undecided rather than foreign: the writer's next file asks again
			Err(err) => {
				debug!("Could not list Studio processes to attribute pid {writer}: {err:#}");

				return false;
			}
		}

		if self.ours.contains(&writer) {
			return true;
		}

		self.foreign.insert(writer);

		false
	}
}

impl fmt::Display for StudioProcesses {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.studio {
			Some(pid) => write!(formatter, "Studio pid {pid}"),
			None => formatter.write_str("any Studio"),
		}
	}
}

/// The writer pid a capture file name carries: `wob-` then the pid then a
/// zero-padded six-digit sequence. `None` for any other name
fn writer_pid(name: &str) -> Option<u32> {
	let digits = name.strip_prefix("wob-")?;

	if digits.len() <= SEQUENCE_DIGITS || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
		return None;
	}

	let pid = &digits[..digits.len() - SEQUENCE_DIGITS];

	// A pid never has a leading zero, so one means the name is shaped
	// differently from what this parser knows
	if pid.starts_with('0') {
		return None;
	}

	pid.parse().ok()
}

/// The pid of the Studio whose plugin holds `client`'s daemon connection
fn plugin_studio(client: &Client) -> Result<u32> {
	let port = client.port();

	// `plugin` is absent when the daemon predates `GET /sync/pending`
	let plugin = client
		.get_endpoint("/sync/pending")
		.ok()
		.filter(|endpoint| !endpoint.unavailable() && endpoint.status < 400)
		.and_then(|endpoint| endpoint.json)
		.and_then(|json| json.pointer("/pending/plugin").cloned());

	if plugin
		.as_ref()
		.and_then(|plugin| plugin.get("connected"))
		.and_then(Value::as_bool)
		== Some(false)
	{
		bail!("No Studio plugin is connected to the daemon on port {port}");
	}

	let Some(peer) = plugin
		.as_ref()
		.and_then(|plugin| plugin.get("peer"))
		.and_then(Value::as_str)
	else {
		return only_studio_on(port);
	};

	let peer: SocketAddr = peer
		.parse()
		.with_context(|| format!("The daemon reported an unreadable plugin address `{peer}`"))?;

	tcp_sockets(peer.port())?
		.into_iter()
		.find(|socket| socket.local_port == peer.port() && socket.remote_port == port)
		.map(|socket| socket.pid)
		.with_context(|| {
			format!(
				"No process owns the plugin's connection from {peer} to port {port}; if the plugin just reconnected, try again"
			)
		})
}

/// The one Studio connected to `port`, for a daemon that does not report its
/// plugin's address
fn only_studio_on(port: u16) -> Result<u32> {
	let connected: BTreeSet<u32> = tcp_sockets(port)?
		.into_iter()
		.filter(|socket| socket.remote_port == port && socket.command.starts_with("RobloxStudio"))
		.map(|socket| socket.pid)
		.collect();

	// A playtest process connected in its own right still belongs to the edit
	// Studio that launched it
	let processes = if connected.len() > 1 {
		studio_processes().unwrap_or_default()
	} else {
		Vec::new()
	};

	let studios: Vec<u32> = connected
		.iter()
		.map(|pid| {
			processes
				.iter()
				.find(|process| process.pid == *pid)
				.and_then(|process| process.pid_flag("-editpid"))
				.unwrap_or(*pid)
		})
		.collect::<BTreeSet<u32>>()
		.into_iter()
		.collect();

	match studios[..] {
		[studio] => Ok(studio),
		[] => bail!("No Roblox Studio holds a connection to the daemon on port {port}"),
		_ => bail!(
			"Studio processes {} all hold connections to the daemon on port {port}, and this daemon build does \
			 not report which one hosts the plugin. Restart the daemon (`wsync daemon restart --project <path>`) \
			 so capture files can be attributed",
			studios.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
		),
	}
}

/// One established TCP socket, as `lsof -F pcn` describes it
#[derive(Debug, PartialEq, Eq)]
struct Socket {
	pid: u32,
	command: String,
	local_port: u16,
	remote_port: u16,
}

/// Every established TCP socket with `port` at either end
fn tcp_sockets(port: u16) -> Result<Vec<Socket>> {
	let selector = format!("-iTCP:{port}");
	let output = run_first(LSOF, &["-nP", &selector, "-sTCP:ESTABLISHED", "-Fpcn"])
		.context("`lsof` is needed to tell this Studio's capture files from other Studios'")?;

	Ok(parse_lsof(&output))
}

/// `lsof -F pcn` output: `p<pid>` opens a process, `c<command>` names it, and
/// each `n<local>-><remote>` is one of its sockets
fn parse_lsof(output: &str) -> Vec<Socket> {
	let mut sockets = Vec::new();
	let mut pid: Option<u32> = None;
	let mut command = String::new();

	for line in output.lines() {
		let mut chars = line.chars();
		let tag = chars.next();
		let value = chars.as_str();

		match tag {
			Some('p') => {
				pid = value.parse().ok();
				command.clear();
			}
			Some('c') => value.clone_into(&mut command),
			Some('n') => {
				let name = value.split_whitespace().next().unwrap_or_default();
				let ports = name
					.split_once("->")
					.and_then(|(local, remote)| Some((endpoint_port(local)?, endpoint_port(remote)?)));

				if let (Some(pid), Some((local_port, remote_port))) = (pid, ports) {
					sockets.push(Socket {
						pid,
						command: command.clone(),
						local_port,
						remote_port,
					});
				}
			}
			_ => {}
		}
	}

	sockets
}

/// The port of `127.0.0.1:61232` or `[::1]:61232`
fn endpoint_port(endpoint: &str) -> Option<u16> {
	endpoint.rsplit_once(':')?.1.parse().ok()
}

/// One running Studio process and its command-line arguments
#[derive(Debug)]
struct Process {
	pid: u32,
	args: Vec<String>,
}

impl Process {
	/// The value following `name` on the command line
	fn flag(&self, name: &str) -> Option<&str> {
		let at = self.args.iter().position(|arg| arg.eq_ignore_ascii_case(name))?;

		self.args.get(at + 1).map(String::as_str)
	}

	fn pid_flag(&self, name: &str) -> Option<u32> {
		self.flag(name)?.parse().ok()
	}
}

/// Every running Studio process
fn studio_processes() -> Result<Vec<Process>> {
	Ok(parse_ps(&run_tool("ps", &["-A", "-ww", "-o", "pid=,args="])?))
}

fn parse_ps(output: &str) -> Vec<Process> {
	output
		.lines()
		.filter_map(|line| {
			let (pid, args) = line.trim_start().split_once(char::is_whitespace)?;

			if !args.contains("RobloxStudio") {
				return None;
			}

			Some(Process {
				pid: pid.parse().ok()?,
				args: args.split_whitespace().map(str::to_owned).collect(),
			})
		})
		.collect()
}

/// `known` plus every playtest server and client `studio` launched. Studio
/// passes `-editpid <studio>` to all of them. Without it, a process counts only
/// when it runs a test task and its `-parentPid` is already ours — the server's
/// names the edit Studio and each client's names the server — because a plain
/// `-parentPid` is also what a Studio opened from another Studio carries
fn test_session(studio: u32, known: &HashSet<u32>, processes: &[Process]) -> HashSet<u32> {
	let mut ours = known.clone();

	loop {
		let before = ours.len();

		for process in processes {
			if ours.contains(&process.pid) {
				continue;
			}

			let belongs = match process.pid_flag("-editpid") {
				Some(edit) => edit == studio,
				None => {
					matches!(process.flag("-task"), Some("StartServer" | "StartClient"))
						&& process
							.pid_flag("-parentPid")
							.is_some_and(|parent| ours.contains(&parent))
				}
			};

			if belongs {
				ours.insert(process.pid);
			}
		}

		if ours.len() == before {
			return ours;
		}
	}
}

/// [`run_tool`] with the first of `programs` that exists
fn run_first(programs: &[&str], args: &[&str]) -> Result<String> {
	for program in programs {
		match run_tool(program, args) {
			Err(err)
				if err
					.downcast_ref::<std::io::Error>()
					.is_some_and(|err| err.kind() == ErrorKind::NotFound) =>
			{
				continue
			}
			result => return result,
		}
	}

	bail!("`{}` was not found", programs[0])
}

/// A system tool's stdout. Exit codes are ignored: `lsof` exits 1 when nothing
/// matches, which is an answer, not a failure
fn run_tool(program: &str, args: &[&str]) -> Result<String> {
	let mut child = Command::new(program)
		.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()?;

	// Drained on its own thread: a full pipe would stop the tool from exiting
	let mut stdout = child.stdout.take().context("the tool's stdout was not captured")?;
	let reader = thread::spawn(move || {
		let mut bytes = Vec::new();

		stdout.read_to_end(&mut bytes).map(|_| bytes)
	});

	let deadline = Instant::now() + TOOL_TIMEOUT;

	while child.try_wait()?.is_none() {
		if Instant::now() >= deadline {
			child.kill().ok();
			child.wait().ok();

			bail!("`{program}` did not finish within {}s", TOOL_TIMEOUT.as_secs());
		}

		thread::sleep(Duration::from_millis(10));
	}

	let bytes = reader
		.join()
		.map_err(|_| anyhow!("reading `{program}`'s output panicked"))?
		.with_context(|| format!("Failed to read `{program}`'s output"))?;

	Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn file_names_carry_the_writer_pid_before_a_six_digit_sequence() {
		assert_eq!(writer_pid("wob-15647003205"), Some(15647));
		assert_eq!(writer_pid("wob-8758001268"), Some(8758));
		assert_eq!(writer_pid("wob-1000000"), Some(1));

		// No room for a pid, a pid with a leading zero, or not the engine's shape
		assert_eq!(writer_pid("wob-003205"), None);
		assert_eq!(writer_pid("wob-0015647003205"), None);
		assert_eq!(writer_pid("wob-15647003205.tmp"), None);
		assert_eq!(writer_pid("wob-1"), None);
		assert_eq!(writer_pid("capture-15647003205"), None);
	}

	#[test]
	fn lsof_output_resolves_both_ends_of_a_connection() {
		// Captured from this machine: Studio 15647's plugin socket and the
		// daemon's accepted end of it, plus an IPv6 connection
		let output = "p15647\ncRobloxStudio\nf99\nn127.0.0.1:61232->127.0.0.1:7978\n\
			p18925\ncwsync\nf15\nn127.0.0.1:7978->127.0.0.1:61232\n\
			p31360\ncRobloxStudio\nf81\nn[::1]:61198->[::1]:7978\n";

		let sockets = parse_lsof(output);

		assert_eq!(
			sockets,
			vec![
				Socket {
					pid: 15647,
					command: "RobloxStudio".into(),
					local_port: 61232,
					remote_port: 7978,
				},
				Socket {
					pid: 18925,
					command: "wsync".into(),
					local_port: 7978,
					remote_port: 61232,
				},
				Socket {
					pid: 31360,
					command: "RobloxStudio".into(),
					local_port: 61198,
					remote_port: 7978,
				},
			]
		);
	}

	/// Command lines as Studio 0.740 wrote them into its own logs for a
	/// two-player test launched from edit Studio 31360
	fn processes() -> Vec<Process> {
		parse_ps(concat!(
			"  1000 /usr/sbin/cfprefsd agent\n",
			"31360 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -userid 136346113 -parentPid 11731 -channel production\n",
			"26849 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -editpid 31360 -numTestServerPlayersUponStartup 2 -task StartServer -parentPid 31360 -instanceId StudioServer\n",
			"26883 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -rbxTransportToken bG9jYWxfdGVzdA== -editpid 31360 -task StartClient -parentPid 26849\n",
			"26946 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -rbxTransportToken bG9jYWxfdGVzdA== -editpid 31360 -task StartClient -parentPid 26849\n",
			// Another project's Studio, opened from 31360's start page
			"49705 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -userid 136346113 -parentPid 31360 -channel production\n",
			// And that Studio's own test client
			"49800 /Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio -editpid 49705 -task StartClient -parentPid 31360\n",
			"11733 /Applications/RobloxStudio.app/Contents/MacOS/RobloxCrashHandler --studioPid 31360\n",
		))
	}

	#[test]
	fn a_playtest_belongs_to_the_studio_named_by_editpid() {
		let processes = processes();

		assert_eq!(processes.len(), 7, "non-Studio processes are dropped: {processes:?}");

		let ours = test_session(31360, &HashSet::from([31360]), &processes);

		assert_eq!(ours, HashSet::from([31360, 26849, 26883, 26946]));
	}

	#[test]
	fn a_studio_opened_from_ours_is_not_ours() {
		// 49705 names 31360 as its parent but runs no test, and 49800 is a
		// test client whose parent is ours but whose -editpid names 49705
		let ours = test_session(31360, &HashSet::from([31360]), &processes());

		assert!(!ours.contains(&49705));
		assert!(!ours.contains(&49800));

		// And from the other side, the foreign Studio owns only its own test
		let theirs = test_session(49705, &HashSet::from([49705]), &processes());

		assert_eq!(theirs, HashSet::from([49705, 49800]));
	}

	#[test]
	fn without_editpid_the_test_task_chain_is_followed() {
		let processes = parse_ps(concat!(
			"500 RobloxStudio -task StartServer -parentPid 400\n",
			"600 RobloxStudio -task StartClient -parentPid 500\n",
			"700 RobloxStudio -parentPid 400\n",
			"800 RobloxStudio -task StartClient -parentPid 999\n",
		));

		let ours = test_session(400, &HashSet::from([400]), &processes);

		assert_eq!(ours, HashSet::from([400, 500, 600]));
	}

	#[test]
	fn an_unrestricted_platform_accepts_any_file_and_a_known_one_only_its_own() {
		let mut unrestricted = StudioProcesses {
			studio: None,
			ours: HashSet::new(),
			foreign: HashSet::new(),
		};

		assert!(unrestricted.wrote(OsStr::new("wob-4242000001")));
		assert!(unrestricted.wrote(OsStr::new("wob-anything")));

		// Pids no process has, so the lookup of the stranger finds nothing
		let mut studio = StudioProcesses {
			studio: Some(3_999_998),
			ours: HashSet::from([3_999_998]),
			foreign: HashSet::new(),
		};

		assert!(studio.wrote(OsStr::new("wob-3999998000001")));
		assert!(!studio.wrote(OsStr::new("wob-3999997000001")));
		assert!(!studio.wrote(OsStr::new("wob-1")));

		// Listed once and remembered, where `ps` exists to list with
		if cfg!(unix) {
			assert!(studio.foreign.contains(&3_999_997));
		}

		assert_eq!(studio.to_string(), "Studio pid 3999998");
		assert_eq!(unrestricted.to_string(), "any Studio");
	}
}
