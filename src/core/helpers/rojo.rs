//! Rojo scope's write rules (see `project::Scope::Rojo`): Studio changes
//! reach disk only in forms Rojo 7 itself reads back unchanged, so a commit
//! made from a Rojo-scope session is indistinguishable from a teammate's.
//!
//! * Only scripts and folders are written — the code classes — and only into
//!   script files or directories. An instance that lives inside a model file
//!   (`.rbxm`, `.rbxmx`, `.model.json`), a data module (`.json`, `.toml`,
//!   `.yaml`), a `.txt`/`.csv` value, or that a project node declares without
//!   a `$path` stays a Studio-side change: Rojo has no live write-back for
//!   those, and the next connect restores them from disk exactly as Rojo would.
//! * A script carries its `Source` in the file and its class in the suffix;
//!   the one other property written is a `RunContext` the suffix cannot
//!   encode, into Rojo's `.meta.json` beside the file. Attributes, tags and
//!   every other property stay in Studio — Rojo never resets what its files
//!   do not mention, so they survive teammates' syncs too.
//! * Existing `.meta.json` files are edited in place: only
//!   `properties.RunContext` changes, every other key (`ignoreUnknownInstances`,
//!   `attributes`, `id`, …), the key order and the indentation stay as the team
//!   wrote them.
//! * A name that Rojo cannot turn into a file name is refused rather than
//!   sanitized: WSync's `originalName` sidecar key means nothing to Rojo.

use anyhow::Result;
use rbx_dom_weak::{types::Variant, ustr, HashMapExt, UstrMap};
use serde_json::{Map, Value};
use std::path::Path;

use crate::{
	core::meta::{Meta, SourceEntry, SourceKind},
	middleware::Middleware,
	util,
	vfs::Vfs,
	Properties,
};

/// Rojo's `validate_file_name` (src/syncback/file_names.rs, Rojo 7.7)
const FORBIDDEN_CHARS: [char; 9] = ['<', '>', ':', '"', '/', '|', '?', '*', '\\'];

const INVALID_WINDOWS_NAMES: [&str; 22] = [
	"CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
	"LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Why Rojo would refuse `name` as a file name, if it would
pub fn invalid_file_name(name: &str) -> Option<&'static str> {
	if name.is_empty() {
		return Some("file names cannot be empty");
	}

	if name.ends_with(' ') {
		return Some("file names cannot end with a space");
	}

	if name.ends_with('.') {
		return Some("file names cannot end with '.'");
	}

	for char in name.chars() {
		if FORBIDDEN_CHARS.contains(&char) {
			return Some("file names cannot contain <, >, :, \", /, |, ?, *, or \\");
		}

		if char.is_control() {
			return Some("file names cannot contain control characters");
		}
	}

	if INVALID_WINDOWS_NAMES.contains(&name) {
		return Some("file names cannot be a reserved Windows name");
	}

	None
}

/// The properties of a Studio instance that Rojo's file forms carry:
/// `Source` and `RunContext` for scripts, nothing for anything else
pub fn carried_properties(class: &str, properties: &Properties) -> Properties {
	let mut carried = UstrMap::new();

	if util::is_script(class) {
		for name in ["Source", "RunContext"] {
			if let Some(value) = properties.get(&ustr(name)) {
				carried.insert(ustr(name), value.clone());
			}
		}
	}

	carried
}

/// Whether the instance behind `meta` is backed by a form Rojo scope may
/// write: a directory (a folder, or a script's `init` folder) or a script
/// file. Model files, data modules, values and project-declared nodes
/// without `$path` are not
pub fn writable_source(meta: &Meta) -> bool {
	let backed = || {
		let relevant = meta.source.relevant();

		relevant.iter().any(|entry| matches!(entry, SourceEntry::Folder(_)))
			|| relevant
				.iter()
				.any(|entry| matches!(entry, SourceEntry::File(path) if is_script_file(path, meta)))
	};

	match meta.source.get() {
		SourceKind::Path(_) => backed(),
		// A project node is writable through its `$path`, when that is a
		// folder or a script file
		SourceKind::Project(_, _, node, _) => node.path.is_some() && backed(),
		SourceKind::None => false,
	}
}

/// Whether `path` reads as a script under `meta`'s sync rules
fn is_script_file(path: &Path, meta: &Meta) -> bool {
	meta.context
		.sync_rules()
		.iter()
		.find_map(|rule| rule.resolve(path).or_else(|| rule.resolve_child(path)))
		.is_some_and(|resolved| {
			matches!(
				resolved.middleware,
				Middleware::ServerScript
					| Middleware::ClientScript
					| Middleware::LocalScript
					| Middleware::RunServerScript
					| Middleware::ModuleScript
					| Middleware::PluginScript
			)
		})
}

/// Whether a source entry is one Rojo scope may delete with its instance
pub fn removable_entry(entry: &SourceEntry, meta: &Meta) -> bool {
	match entry {
		SourceEntry::Project(_) => false,
		SourceEntry::Folder(_) | SourceEntry::Data(_) => true,
		SourceEntry::File(path) => is_script_file(path, meta),
	}
}

/// The RunContext enum value Rojo writes in a `.meta.json`
fn run_context_name(value: u32) -> Option<&'static str> {
	match value {
		0 => Some("Legacy"),
		1 => Some("Server"),
		2 => Some("Client"),
		3 => Some("Plugin"),
		_ => None,
	}
}

/// Writes the leftover `properties` a script file could not carry into the
/// Rojo `.meta.json` at `path`. Only `RunContext` is ever left over (see
/// [`carried_properties`]); with none, an existing `properties.RunContext` is
/// removed. Every other key of an existing file is kept verbatim. Returns the
/// path when a meta file exists afterwards
pub fn write_meta<'a>(path: &'a Path, properties: &Properties, vfs: &Vfs) -> Result<Option<&'a Path>> {
	let run_context = match properties.get(&ustr("RunContext")) {
		Some(Variant::Enum(value)) => run_context_name(value.to_u32()),
		_ => None,
	};

	let existing = if vfs.exists(path) {
		Some(vfs.read_to_string(path)?)
	} else {
		None
	};

	let mut root: Map<String, Value> = match existing.as_deref().map(str::trim) {
		Some("") | None => Map::new(),
		Some(contents) => match serde_json::from_str(contents)? {
			Value::Object(map) => map,
			_ => anyhow::bail!("{} is not a JSON object", path.display()),
		},
	};

	let had_run_context = root
		.get("properties")
		.and_then(Value::as_object)
		.is_some_and(|properties| properties.contains_key("RunContext"));

	match run_context {
		Some(run_context) => {
			let unchanged = root
				.get("properties")
				.and_then(|properties| properties.get("RunContext"))
				.and_then(Value::as_str)
				== Some(run_context);

			if unchanged {
				return Ok(Some(path));
			}

			let properties = root.entry("properties").or_insert_with(|| Value::Object(Map::new()));

			if !properties.is_object() {
				*properties = Value::Object(Map::new());
			}

			properties
				.as_object_mut()
				.unwrap()
				.insert(String::from("RunContext"), Value::String(run_context.to_owned()));
		}
		None => {
			if !had_run_context {
				return Ok(existing.is_some().then_some(path));
			}

			let properties = root.get_mut("properties").and_then(Value::as_object_mut).unwrap();
			properties.remove("RunContext");

			if properties.is_empty() {
				root.remove("properties");
			}

			// The file held nothing but the RunContext it no longer needs
			if root.is_empty() {
				vfs.remove(path)?;
				return Ok(None);
			}
		}
	}

	let indent = existing
		.as_deref()
		.map(detect_indent)
		.unwrap_or_else(|| String::from("  "));
	let mut contents = to_json(&Value::Object(root), &indent)?;

	// Keep the file's own line ending at the end, Rojo-style files end in one
	if existing.as_deref().is_none_or(|existing| existing.ends_with('\n')) {
		contents.push('\n');
	}

	vfs.write(path, contents.as_bytes())?;

	Ok(Some(path))
}

/// The indentation unit of a JSON file: its first indented line's leading
/// whitespace, two spaces when it has none
fn detect_indent(contents: &str) -> String {
	contents
		.lines()
		.skip(1)
		.map(|line| {
			line.chars()
				.take_while(|char| *char == ' ' || *char == '\t')
				.collect::<String>()
		})
		.find(|indent| !indent.is_empty())
		.unwrap_or_else(|| String::from("  "))
}

fn to_json(value: &Value, indent: &str) -> Result<String> {
	let mut buffer = Vec::new();
	let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
	let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);

	serde::Serialize::serialize(value, &mut serializer)?;

	Ok(String::from_utf8(buffer)?)
}

/// `source` re-encoded with the line endings of the file it replaces, so a
/// Studio edit to a CRLF file in a team repository does not rewrite every line
pub fn match_line_endings(source: String, existing: Option<&[u8]>) -> String {
	let crlf = existing.is_some_and(|bytes| bytes.windows(2).any(|pair| pair == b"\r\n"));

	if crlf && !source.contains("\r\n") {
		source.replace('\n', "\r\n")
	} else {
		source
	}
}

/// WSync's own files in a Rojo-scope repository. None of them is the team's;
/// all are listed in `.git/info/exclude` so they can never be committed by
/// accident (the team's `.gitignore` is theirs and is never edited)
pub const LOCAL_ONLY_PATTERNS: [&str; 7] = [
	"wsync.toml",
	"wsync.md",
	".wsync-backups/",
	".wsync-artifacts/",
	".wsync-workflows/",
	".wsync-state/",
	"*.wsync-reshape/",
];

fn git(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
	std::process::Command::new("git")
		.arg("-C")
		.arg(dir)
		.args(args)
		.stdin(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.output()
		.ok()
}

/// Whether `dir` is inside a git work tree
pub fn in_git(dir: &Path) -> bool {
	git(dir, &["rev-parse", "--is-inside-work-tree"]).is_some_and(|output| output.status.success())
}

/// Whether git tracks `path` (a file or anything under a directory)
pub fn git_tracked(dir: &Path, path: &Path) -> bool {
	let Some(path) = path.to_str() else {
		return false;
	};

	git(dir, &["ls-files", "--error-unmatch", "--", path]).is_some_and(|output| output.status.success())
}

/// Adds the `patterns` missing from the repository's `.git/info/exclude` — a
/// local, never-committed ignore list. No-op outside git. Returns the
/// patterns added
pub fn exclude_locally(dir: &Path, patterns: &[&str]) -> Vec<String> {
	let Some(output) = git(dir, &["rev-parse", "--git-path", "info/exclude"]) else {
		return Vec::new();
	};

	if !output.status.success() {
		return Vec::new();
	}

	let relative = String::from_utf8_lossy(&output.stdout).trim().to_owned();
	let exclude = if Path::new(&relative).is_absolute() {
		std::path::PathBuf::from(relative)
	} else {
		dir.join(relative)
	};

	let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
	let present: Vec<String> = existing.lines().map(|line| line.trim().to_owned()).collect();
	let has = |line: &str| present.iter().any(|present| present == line);

	let missing: Vec<String> = patterns
		.iter()
		.filter(|pattern| !has(pattern))
		.map(|pattern| pattern.to_string())
		.collect();

	if missing.is_empty() {
		return missing;
	}

	let mut contents = existing;

	if !contents.is_empty() && !contents.ends_with('\n') {
		contents.push('\n');
	}

	if !has(EXCLUDE_HEADER) {
		contents.push_str(EXCLUDE_HEADER);
		contents.push('\n');
	}

	for pattern in &missing {
		contents.push_str(pattern);
		contents.push('\n');
	}

	if let Some(parent) = exclude.parent() {
		std::fs::create_dir_all(parent).ok();
	}

	match std::fs::write(&exclude, contents) {
		Ok(()) => missing,
		Err(err) => {
			log::warn!("Failed to update {}: {err}", exclude.display());
			Vec::new()
		}
	}
}

const EXCLUDE_HEADER: &str = "# WSync (Rojo scope): local files, never committed";

/// Prepares a Rojo-scope workspace before anything is written into it:
/// WSync's own files are excluded from git locally, and the workspace's
/// `wsync.toml` records `rojo_compat`, so the repository stays in Rojo scope
/// whichever WSync entry point (CLI, app, a later `wsync`) serves it next
pub fn prepare_workspace(dir: &Path) {
	mark_workspace(dir);

	if !in_git(dir) {
		return;
	}

	let added = exclude_locally(dir, &LOCAL_ONLY_PATTERNS);

	if !added.is_empty() {
		log::info!(
			"Rojo scope: kept WSync's own files out of git via .git/info/exclude ({})",
			added.join(", ")
		);
	}
}

/// Makes sure the workspace's `wsync.toml` sets `rojo_compat = true`
fn mark_workspace(dir: &Path) {
	if workspace_key(dir, "rojo_compat").is_some() {
		return;
	}

	set_workspace_key(
		dir,
		"rojo_compat",
		"true",
		"# This is a team Rojo repository: WSync serves it exactly the way Rojo does\n\
		 # (Rojo scope). Local to this machine, never committed (.git/info/exclude)",
	);
}

/// The raw value of `key` in the workspace's `wsync.toml`, if set
fn workspace_key(dir: &Path, key: &str) -> Option<String> {
	let existing = std::fs::read_to_string(dir.join("wsync.toml")).ok()?;

	existing.lines().find_map(|line| {
		let rest = line.trim().strip_prefix(key)?.trim_start();
		rest.strip_prefix('=').map(|value| value.trim().to_owned())
	})
}

/// Sets `key = value` in the workspace's `wsync.toml`: the existing line is
/// replaced in place, otherwise `comment` and the line are appended
pub fn set_workspace_key(dir: &Path, key: &str, value: &str, comment: &str) {
	let path = dir.join("wsync.toml");
	let existing = std::fs::read_to_string(&path).unwrap_or_default();
	let line = format!("{key} = {value}");
	let mut replaced = false;

	let mut contents: String = existing
		.lines()
		.map(|current| {
			let matches = current
				.trim()
				.strip_prefix(key)
				.is_some_and(|rest| rest.trim_start().starts_with('='));

			if matches && !replaced {
				replaced = true;
				line.clone()
			} else {
				current.to_owned()
			}
		})
		.collect::<Vec<String>>()
		.join("\n");

	if !contents.is_empty() {
		contents.push('\n');
	}

	if !replaced {
		if !comment.is_empty() {
			contents.push_str(comment);
			contents.push('\n');
		}

		contents.push_str(&line);
		contents.push('\n');
	}

	if let Err(err) = std::fs::write(&path, contents) {
		log::warn!("Failed to update {}: {err}", path.display());
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rbx_dom_weak::types::Enum;
	use std::fs;

	#[test]
	fn rojo_file_name_rules() {
		assert!(invalid_file_name("Startup").is_none());
		assert!(invalid_file_name("Kevlar + Helmet").is_none());
		assert!(invalid_file_name("Get 40 Pistol Kills").is_none());
		assert!(invalid_file_name("a/b").is_some());
		assert!(invalid_file_name("what?").is_some());
		assert!(invalid_file_name("trailing ").is_some());
		assert!(invalid_file_name("trailing.").is_some());
		assert!(invalid_file_name("CON").is_some());
		assert!(invalid_file_name("").is_some());
	}

	fn with_run_context(value: u32) -> Properties {
		let mut properties = Properties::new();
		properties.insert(ustr("RunContext"), Variant::Enum(Enum::from_u32(value)));
		properties
	}

	#[test]
	fn meta_edits_keep_the_teams_keys_order_and_indent() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("init.meta.json");
		fs::write(&path, "{\n    \"ignoreUnknownInstances\": true\n}").unwrap();

		let vfs = Vfs::new(false);

		write_meta(&path, &with_run_context(2), &vfs).unwrap();
		assert_eq!(
			fs::read_to_string(&path).unwrap(),
			"{\n    \"ignoreUnknownInstances\": true,\n    \"properties\": {\n        \"RunContext\": \"Client\"\n    }\n}"
		);

		// Taking the RunContext back out restores the team's file exactly
		write_meta(&path, &Properties::new(), &vfs).unwrap();
		assert_eq!(
			fs::read_to_string(&path).unwrap(),
			"{\n    \"ignoreUnknownInstances\": true\n}"
		);
	}

	#[test]
	fn a_meta_file_written_only_for_run_context_goes_away_with_it() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("Thing.meta.json");
		let vfs = Vfs::new(false);

		assert!(write_meta(&path, &Properties::new(), &vfs).unwrap().is_none());
		assert!(!path.exists(), "nothing to say, no file");

		write_meta(&path, &with_run_context(1), &vfs).unwrap();
		assert_eq!(
			fs::read_to_string(&path).unwrap(),
			"{\n  \"properties\": {\n    \"RunContext\": \"Server\"\n  }\n}\n"
		);

		assert!(write_meta(&path, &Properties::new(), &vfs).unwrap().is_none());
		assert!(!path.exists());
	}

	#[test]
	fn crlf_files_stay_crlf() {
		assert_eq!(match_line_endings("a\nb\n".into(), Some(b"x\r\ny\r\n")), "a\r\nb\r\n");
		assert_eq!(match_line_endings("a\nb\n".into(), Some(b"x\ny\n")), "a\nb\n");
		assert_eq!(match_line_endings("a\nb\n".into(), None), "a\nb\n");
	}
}
