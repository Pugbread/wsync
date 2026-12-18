//! `source` — the live script source, or the file backing an instance on
//! disk (source.json).
//!
//! Live source reads `Source` through the plugin's `ScriptEditorService`
//! path, which is a *loose* divergence diagnostic: an open editor draft makes
//! `Source` unreliable, so a mismatch against disk is not by itself proof of
//! divergence.
//!
//! `--disk` never needs the daemon. It resolves the instance through the
//! project's own middleware projection in-process, so `.model.json`,
//! `.rbxm`, and `.data.json`-backed instances answer as well as plain script
//! files.

use anyhow::{bail, Context, Result};
use clap::Parser;
use colored::Colorize;
use serde_json::{json, Value};
use std::{fs, path::PathBuf};

use crate::{
	cli::client::{path_arg, print_json, Client, Target, Targeting},
	config::Config,
	core::{meta::SourceEntry, Core},
	ext::PathExt,
	project::Project,
};

/// Print an instance's script source from live Studio, or the content of the
/// file backing it on disk
#[derive(Parser)]
#[command(
	long_about = "Print an instance's script source from live Studio, or the content of the file backing it on disk.\n\n\
	              Live source is read through the plugin's ScriptEditorService path and is a loose divergence \
	              diagnostic only: while an editor draft is open for that script the live Source is unreliable, so a \
	              mismatch against disk is not by itself proof of divergence. To verify an edit, use the narrowest \
	              `wsync lint --path` plus a local file read.\n\n\
	              WSync writes editor/draft text, and an edit-mode `require` runs the committed `.Source`, which can \
	              lag behind it; `wsync eval --drafts` runs the editor text.\n\n\
	              --disk resolves the target through the sync middleware and needs no daemon."
)]
#[command(group(clap::ArgGroup::new("studio_path").required(true).multiple(true).args(["path", "positional_path"])))]
pub struct Source {
	#[command(flatten)]
	targeting: Targeting,

	/// Studio path, `/`-separated
	#[arg(value_name = "STUDIO-PATH")]
	positional_path: Option<String>,

	/// Studio path (the named form of the positional path)
	#[arg(long, value_name = "STUDIO-PATH")]
	path: Option<String>,

	/// Save source only after a successful read, replacing the file atomically
	#[arg(short, long, value_name = "FILE")]
	output: Option<PathBuf>,

	/// Read the file backing the instance on disk instead of live Studio
	#[arg(long)]
	disk: bool,

	/// Print machine-readable JSON
	#[arg(long, alias = "json")]
	raw: bool,
}

impl Source {
	pub fn main(self) -> Result<()> {
		let path = path_arg(self.path.clone(), self.positional_path.clone())?.context("A Studio path is required")?;
		let path = path.as_str();
		if self.disk {
			return self.read_disk(path);
		}

		let client = Client::connect(&self.targeting)?;
		let value = client.value("get", json!({ "path": path, "prop": "Source" }), self.raw)?;

		let source = match &value {
			Value::String(source) => source.clone(),
			Value::Null => bail!("{path} has no readable Source property"),
			// A codec-tagged value means the property is not a plain string
			other => bail!("Source of {path} is not a string value: {other}"),
		};
		if let Some(output) = &self.output {
			write_source(output, &source)?;
		}

		if self.raw {
			print_json(&json!({
				"ok": true,
				"path": path,
				"from": "studio",
				"file": null,
				"source": source,
				"output": self.output,
			}));

			return Ok(());
		}

		if let Some(output) = &self.output {
			println!("{}", output.display());
			return Ok(());
		}
		print!("{source}");

		if !source.ends_with('\n') {
			println!();
		}

		Ok(())
	}

	/// Resolves the instance through the project's middleware projection and
	/// prints the file backing it
	fn read_disk(&self, path: &str) -> Result<()> {
		let target = Target::resolve(&self.targeting)?;

		if !target.project_exists {
			bail!(
				"No project file at {} — `--disk` reads through the project's own sync rules",
				target.project_path.to_string().bold()
			);
		}

		Config::load_workspace(target.project_path.get_parent());

		let project = Project::load(&target.project_path)?;
		let core = Core::new(project, false)?;
		let file = resolve_file(&core, path)?;

		let source = fs::read_to_string(&file)
			.with_context(|| format!("Failed to read {} (is it a binary model file?)", file.to_string()))?;
		if let Some(output) = &self.output {
			write_source(output, &source)?;
		}

		if self.raw {
			print_json(&json!({
				"ok": true,
				"path": path,
				"from": "disk",
				"file": file.to_string(),
				"source": source,
				"output": self.output,
			}));

			return Ok(());
		}

		if let Some(output) = &self.output {
			println!("{}", output.display());
			return Ok(());
		}
		print!("{source}");

		if !source.ends_with('\n') {
			println!();
		}

		Ok(())
	}
}

fn write_source(output: &std::path::Path, source: &str) -> Result<()> {
	use std::io::Write;
	let temp = output.with_file_name(format!(".wsync-source-{}.tmp", uuid::Uuid::new_v4()));
	let result = (|| -> Result<()> {
		let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
		file.write_all(source.as_bytes())?;
		file.sync_all()?;
		drop(file);
		fs::rename(&temp, output)?;
		Ok(())
	})();
	if result.is_err() {
		let _ = fs::remove_file(&temp);
	}
	result.with_context(|| format!("Failed to save source to {}", output.display()))
}

/// Walks the project's projected tree by Studio path segments and returns
/// the file the instance is backed by
fn resolve_file(core: &Core, studio_path: &str) -> Result<PathBuf> {
	let tree = core.tree();
	let mut current = tree.inner().root_ref();
	let mut walked = String::new();

	for segment in studio_path.split('/').filter(|segment| !segment.is_empty()) {
		let instance = tree
			.get_instance(current)
			.with_context(|| format!("Projected tree is missing the instance at {walked}"))?;

		let next = instance
			.children()
			.iter()
			.copied()
			.find(|child| tree.get_instance(*child).is_some_and(|child| child.name == segment));

		match next {
			Some(next) => current = next,
			None => bail!(
				"`{segment}` is not projected to disk under `{}`. The live tree is wider than the disk projection — \
				 drop --disk to read the Studio-side source",
				if walked.is_empty() { "the DataModel" } else { &walked }
			),
		}

		if !walked.is_empty() {
			walked.push('/');
		}

		walked.push_str(segment);
	}

	if walked.is_empty() {
		bail!("--path must name an instance; the DataModel root has no file behind it");
	}

	let meta = tree
		.get_meta(current)
		.with_context(|| format!("No sync metadata recorded for {walked}"))?;

	// File first (the script or model itself), then the sidecar, then the
	// project file for `$path`-less project nodes
	let entries = meta.source.relevant();
	let file = entries
		.iter()
		.find(|entry| matches!(entry, SourceEntry::File(_)))
		.or_else(|| entries.iter().find(|entry| matches!(entry, SourceEntry::Data(_))))
		.or_else(|| entries.iter().find(|entry| matches!(entry, SourceEntry::Project(_))));

	match file {
		Some(entry) => Ok(entry.path().to_owned()),
		None => {
			let paths: Vec<String> = entries.iter().map(|entry| entry.path().to_string()).collect();

			if paths.is_empty() {
				bail!("{walked} is not backed by any file on disk");
			}

			bail!(
				"{walked} is backed by a directory, not a file ({}) — name a child instance instead",
				paths.join(", ")
			)
		}
	}
}
