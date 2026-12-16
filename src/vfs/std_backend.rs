use crossbeam_channel::Receiver;
use file_id::{get_file_id, FileId};
use log::{debug, warn};
use std::{
	collections::HashMap,
	fs,
	io::{Error, Result},
	path::{Path, PathBuf},
	time::Instant,
};

use super::{debouncer::VfsDebouncer, VfsBackend, VfsEvent};
use crate::config::Config;

pub struct StdBackend {
	debouncer: Option<VfsDebouncer>,
	watched_paths: Vec<PathBuf>,
	/// Which directory each recursive watch was opened on (`renew_watches`)
	watched_dirs: HashMap<PathBuf, FileId>,
}

impl StdBackend {
	pub fn new(watch: bool) -> Self {
		Self {
			// One-shot builds and staging trees need no OS watcher,
			// debouncer thread, release thread, or self-write history.
			debouncer: watch.then(VfsDebouncer::new),
			watched_paths: Vec::new(),
			watched_dirs: HashMap::new(),
		}
	}

	fn note_self_write(&self, path: &Path) {
		if let Some(debouncer) = &self.debouncer {
			debouncer.note_self_write(path);
		}
	}
}

impl VfsBackend for StdBackend {
	fn read(&self, path: &Path) -> Result<Vec<u8>> {
		fs::read(path)
	}

	fn read_to_string(&self, path: &Path) -> Result<String> {
		let contents = fs::read_to_string(path)?;

		if Config::new().ignore_line_endings && contents.contains('\r') {
			return Ok(contents.replace("\r\n", "\n").replace("\r", "\n"));
		}

		Ok(contents)
	}

	fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
		let mut paths = Vec::new();

		for entry in fs::read_dir(path)? {
			paths.push(entry?.path());
		}

		Ok(paths)
	}

	fn list_entries(&self, path: &Path) -> Result<Vec<super::ListedEntry>> {
		super::disk_entries(path)
	}

	// Every write through the VFS is the processor's own: noted so the event
	// it causes is dropped as an echo instead of being synced back

	fn write(&mut self, path: &Path, contents: &[u8]) -> Result<()> {
		self.note_self_write(path);
		fs::write(path, contents)
	}

	fn create_dir(&mut self, path: &Path) -> Result<()> {
		self.note_self_write(path);
		fs::create_dir_all(path)
	}

	fn rename(&mut self, from: &Path, to: &Path) -> Result<()> {
		self.note_self_write(from);
		self.note_self_write(to);
		fs::rename(from, to)
	}

	fn remove(&mut self, path: &Path) -> Result<()> {
		self.note_self_write(path);
		self.unwatch(path)?;

		if Config::new().move_to_bin {
			trash::delete(path).map_err(Error::other)
		} else if path.is_dir() {
			fs::remove_dir_all(path)
		} else {
			fs::remove_file(path)
		}
	}

	fn exists(&self, path: &Path) -> bool {
		path.exists()
	}

	fn is_dir(&self, path: &Path) -> bool {
		path.is_dir()
	}

	fn is_file(&self, path: &Path) -> bool {
		path.is_file()
	}

	fn watch(&mut self, path: &Path, recursive: bool) -> Result<()> {
		let Some(debouncer) = &mut self.debouncer else {
			return Ok(());
		};

		if self.watched_paths.iter().any(|p| path.starts_with(p)) {
			return Ok(());
		}

		// Read before the watch opens: a swap in between then looks like a
		// replaced directory and is picked up, instead of going unnoticed
		let dir = if recursive { get_file_id(path).ok() } else { None };

		debouncer.watch(path, recursive)?;

		if let Some(dir) = dir {
			self.watched_dirs.insert(path.to_owned(), dir);
		}

		self.watched_paths.push(path.to_owned());

		Ok(())
	}

	fn unwatch(&mut self, path: &Path) -> Result<()> {
		let Some(debouncer) = &mut self.debouncer else {
			return Ok(());
		};

		self.watched_paths.retain(|p| {
			let unwatch = p.starts_with(path);

			if unwatch {
				self.watched_dirs.remove(p);
				debouncer.unwatch(p).ok();
			}

			!unwatch
		});

		Ok(())
	}

	fn renew_watches(&mut self) -> Vec<PathBuf> {
		// FSEvents watches paths, so there a replaced directory stays watched
		if cfg!(target_os = "macos") {
			return Vec::new();
		}

		let replaced: Vec<(PathBuf, FileId)> = self
			.watched_dirs
			.iter()
			.filter_map(|(path, watched)| {
				// Missing for now (mid-swap, or deleted): looked at again next time
				let current = get_file_id(path).ok()?;
				(current != *watched).then(|| (path.clone(), current))
			})
			.collect();

		let Some(debouncer) = &mut self.debouncer else {
			return Vec::new();
		};

		replaced
			.into_iter()
			.filter_map(|(path, current)| {
				debouncer.unwatch(&path).ok();

				// Left on the old id when it fails, so the next pass retries
				if let Err(err) = debouncer.watch(&path, true) {
					warn!("Failed to watch the replaced directory {path:?}: {err}");
					return None;
				}

				debug!("{path:?} was replaced by another directory; watching the new one");
				self.watched_dirs.insert(path.clone(), current);

				Some(path)
			})
			.collect()
	}

	fn pause(&mut self) {
		if let Some(debouncer) = &mut self.debouncer {
			debouncer.pause();
		}
	}

	fn resume(&mut self) {
		if let Some(debouncer) = &mut self.debouncer {
			debouncer.resume();
		}
	}

	fn receiver(&self) -> Receiver<VfsEvent> {
		self.debouncer
			.as_ref()
			.map_or_else(crossbeam_channel::never, VfsDebouncer::receiver)
	}

	fn last_flush(&self) -> Option<Instant> {
		self.debouncer.as_ref().and_then(VfsDebouncer::last_flush)
	}

	fn delivered_through(&self, cutoff: Instant) -> bool {
		self.debouncer.as_ref().map_or_else(
			|| Instant::now() >= cutoff,
			|debouncer| debouncer.delivered_through(cutoff),
		)
	}

	fn suppressed_events(&self) -> u64 {
		self.debouncer.as_ref().map_or(0, VfsDebouncer::suppressed)
	}

	fn held_events(&self) -> usize {
		self.debouncer.as_ref().map_or(0, VfsDebouncer::held)
	}
}
