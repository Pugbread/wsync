use anyhow::Result;
use log::{debug, error, trace, warn};
use rbx_dom_weak::{types::Variant, ustr, InstanceBuilder, WeakDom};
use roblox_install::RobloxStudio;
use std::{
	collections::HashMap,
	fs::{self, File},
	io::BufWriter,
	path::Path,
	process,
	sync::{
		atomic::{AtomicBool, Ordering},
		RwLock,
	},
	thread,
};

use crate::{ext::PathExt, util, Properties};

const CUSTOM_MESH_PART_PROPERTIES: [&str; 2] = ["MeshContent", "InitialSize"];

static INDEX: RwLock<u32> = RwLock::new(0);

/// Whether this process writes MeshPart mesh models at all. Only the Studio
/// plugin reads them (through `meshSource`), so only a serving daemon needs
/// them; `build`, `sourcemap`, `lint` and `source --disk` would just be
/// writing files nobody loads
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Set after the first failed write: the next would fail the same way (on
/// macOS, App Management blocks writes into another app's bundle), so it is
/// said once and not retried for every MeshPart
static FAILED: AtomicBool = AtomicBool::new(false);

/// Turns the mesh models on for this process (a serving daemon)
pub fn enable() {
	ENABLED.store(true, Ordering::Relaxed);
}

pub fn save_mesh(properties: &Properties) -> Option<String> {
	let mut mesh_properties: HashMap<&str, Variant> = HashMap::new();

	for property in CUSTOM_MESH_PART_PROPERTIES {
		if let Some(value) = properties.get(&ustr(property)) {
			mesh_properties.insert(property, value.clone());
		}
	}

	if mesh_properties.is_empty() {
		return None;
	}

	if !ENABLED.load(Ordering::Relaxed) || FAILED.load(Ordering::Relaxed) {
		return None;
	}

	let dom = WeakDom::new(InstanceBuilder::new("MeshPart").with_properties(mesh_properties));

	trace!("Writing MeshPart temporary binary model");

	let result = || -> Result<String> {
		let pid = process::id().to_string();
		let path = RobloxStudio::locate()?.content_path().join("wsync").join(&pid);

		let index = *INDEX.read().unwrap();

		if index == 0 {
			let path = path.clone();

			thread::spawn(move || match clear(&path) {
				Ok(_) => debug!("Cleared temporary mesh models"),
				Err(err) => error!("Failed to clear temporary mesh models: {err}"),
			});
		}

		if !path.exists() {
			fs::create_dir_all(&path)?;
		}

		let name = index.to_string();
		let writer = BufWriter::new(File::create(path.join(&name))?);

		rbx_binary::to_writer(writer, &dom, &[dom.root_ref()])?;

		Ok(pid + "/" + &name)
	}();

	match result {
		Ok(name) => {
			let mut index = INDEX.write().unwrap();
			*index += 1;

			Some(name)
		}
		Err(err) => {
			if !FAILED.swap(true, Ordering::Relaxed) {
				warn!(
					"Cannot write MeshPart mesh models into Roblox Studio's content folder ({err}), so MeshParts synced \
					from disk keep the mesh Studio already has. On macOS, allow your terminal (or WSync) under System \
					Settings → Privacy & Security → App Management. This is reported once"
				);
			}

			None
		}
	}
}

fn clear(path: &Path) -> Result<()> {
	let ignore_name = path.get_name();
	let parent = path.get_parent();

	if !parent.exists() {
		return Ok(());
	}

	for entry in fs::read_dir(parent)? {
		let path = entry?.path();
		let name = path.get_name();

		if name == ignore_name {
			continue;
		}

		if path.is_dir() && !name.parse().is_ok_and(util::process_exists) {
			fs::remove_dir_all(&path)?;
		}
	}

	Ok(())
}
