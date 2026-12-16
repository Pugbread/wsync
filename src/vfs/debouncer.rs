use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use log::{debug, trace, warn};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use notify_debouncer_full::{new_debouncer_opt, DebounceEventResult, DebouncedEvent, Debouncer, NoCache};
use std::{
	collections::HashMap,
	io::{self, Result},
	path::{Path, PathBuf},
	sync::{
		atomic::{AtomicU64, Ordering},
		Arc, Mutex, RwLock,
	},
	thread,
	time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
use notify::event::DataChange;

#[cfg(not(target_os = "windows"))]
use notify::event::ModifyKind;

#[cfg(target_os = "linux")]
use notify::event::{AccessKind, AccessMode, RenameMode};

use super::VfsEvent;
use crate::constants::SYNCBACK_DEBOUNCE_TIME;

#[cfg(target_os = "linux")]
const DEBOUNCE_TIME: Duration = Duration::from_micros(500);

/// How long the debouncer holds a raw watcher event before emitting it. A
/// flush pass that started at `t` has emitted every event that arrived at or
/// before `t - DEBOUNCE_TIMEOUT` (see [`VfsDebouncer::last_flush`])
pub const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(100);

macro_rules! event_path {
	($event:expr) => {
		$event.paths.first().unwrap().to_owned()
	};
}

#[cfg(target_os = "linux")]
struct DebounceContext {
	time: Instant,
	path: PathBuf,
}

/// How long a path the processor wrote itself is remembered as a likely echo
const SELF_WRITE_MEMORY: Duration = Duration::from_secs(10);

/// Events that arrived while the processor was writing, waiting for the write
/// window (pause + [`SYNCBACK_DEBOUNCE_TIME`]) to close, and the paths the
/// processor wrote meanwhile
#[derive(Default)]
struct Held {
	events: Vec<VfsEvent>,
	self_writes: HashMap<PathBuf, Instant>,
}

impl Held {
	/// An event is an echo when it concerns a path the processor wrote (or
	/// something inside a directory it wrote)
	fn is_echo(&self, path: &Path) -> bool {
		path.ancestors().any(|ancestor| self.self_writes.contains_key(ancestor))
	}
}

pub struct VfsDebouncer {
	inner: Debouncer<RecommendedWatcher, NoCache>,
	pause_state: Arc<RwLock<(bool, Instant)>>,
	receiver: Receiver<VfsEvent>,
	suppressed: Arc<AtomicU64>,
	held: Arc<Mutex<Held>>,
	wake: Sender<()>,
}

impl VfsDebouncer {
	pub fn new() -> Self {
		let (sender, receiver) = crossbeam_channel::unbounded();

		let pause_state = Arc::new(RwLock::new((false, Instant::now())));
		let local_pause_state = pause_state.clone();
		let suppressed = Arc::new(AtomicU64::new(0));
		let held = Arc::new(Mutex::new(Held::default()));
		let local_held = held.clone();
		// One pending wake covers the entire batch. The last sender goes
		// away with the watcher, so a dropped VFS leaves no polling thread.
		let (wake, work) = crossbeam_channel::bounded(1);
		let event_wake = wake.clone();

		#[cfg(target_os = "linux")]
		let mut context = DebounceContext {
			time: Instant::now(),
			path: PathBuf::new(),
		};

		// Translation runs inside the debouncer's own flush pass (not on a
		// relay thread), so once a pass completes its events are already in
		// the processor's channel — which is what lets `wait-synced` observe
		// the debouncer as drained instead of guessing with a sleep
		let release_sender = sender.clone();

		let handler = move |result: DebounceEventResult| {
			let events = match result {
				Ok(events) => events,
				Err(errors) => {
					warn!("File watcher reported errors: {errors:?}");
					return;
				}
			};

			let (is_paused, timestamp) = *local_pause_state.read().unwrap();
			let writing = is_paused || timestamp.elapsed() < SYNCBACK_DEBOUNCE_TIME;

			// While the processor writes (a Studio change, a connect apply),
			// events are held rather than dropped: most are the echo of that
			// write, but an unrelated edit landing in the same window is real
			// work. The release thread below replays what is not an echo once
			// the window closes
			let mut held = writing.then(|| local_held.lock().unwrap());

			for event in events {
				trace!("Debouncing event, paths: {:?}, kind: {:?}", event.paths, event.kind);

				#[cfg(not(target_os = "linux"))]
				let translated = debounce(&event);

				#[cfg(target_os = "linux")]
				let translated = debounce(&event, &mut context);

				if let Some(translated) = translated {
					match held.as_mut() {
						Some(held) => {
							if held.events.is_empty() {
								event_wake.try_send(()).ok();
							}
							held.events.push(translated);
						}
						None => {
							sender.send(translated).ok();
						}
					}
				}
			}
		};

		// Releases held events once the write window has closed: echoes of the
		// processor's own writes are dropped (and counted), everything else is
		// delivered as if it had just arrived. The processor re-reads disk for
		// each event, so a late delivery sees the file as it is now
		{
			let pause_state = pause_state.clone();
			let held = held.clone();
			let suppressed = suppressed.clone();
			let sender = release_sender;

			thread::Builder::new()
				.name("vfs-held".into())
				.spawn(move || {
					let mut timeout = None;
					loop {
						let disconnected = match timeout {
							Some(wait) => work.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected),
							None => work.recv().is_err(),
						};
						if disconnected {
							break;
						}

						// A pause has no fixed end. Resume always signals us, so
						// there is no polling during a long write or while idle.
						let state = pause_state.read().unwrap();
						if state.0 {
							timeout = None;
							continue;
						}
						let remaining = SYNCBACK_DEBOUNCE_TIME.saturating_sub(state.1.elapsed());
						if !remaining.is_zero() {
							timeout = Some(remaining);
							continue;
						}
						let mut held = held.lock().unwrap();
						drop(state);

						held.self_writes
							.retain(|_, written| written.elapsed() < SELF_WRITE_MEMORY);
						timeout = (!held.self_writes.is_empty()).then_some(SELF_WRITE_MEMORY);

						if held.events.is_empty() {
							continue;
						}

						let events = std::mem::take(&mut held.events);
						let mut released = 0;
						let mut echoes = 0;

						for event in events {
							if held.is_echo(event.path()) {
								echoes += 1;
							} else {
								released += 1;
								sender.send(event).ok();
							}
						}

						suppressed.fetch_add(echoes, Ordering::Relaxed);

						if released > 0 {
							debug!("Released {released} held file event(s), dropped {echoes} echo(es)");
						}
					}
				})
				.expect("failed to spawn the held-event thread");
		}

		// WSync resolves renames by projected name and class. With rename
		// merging off, the debouncer never compares file IDs. Populating
		// that cache would walk every served directory a second time.
		let debouncer = new_debouncer_opt(
			DEBOUNCE_TIMEOUT,
			None,
			handler,
			false,
			NoCache,
			notify::Config::default(),
		)
		.unwrap();

		Self {
			inner: debouncer,
			pause_state,
			receiver,
			suppressed,
			held,
			wake,
		}
	}

	pub fn watch(&mut self, path: &Path, recursive: bool) -> Result<()> {
		let recursive = if recursive {
			RecursiveMode::Recursive
		} else {
			RecursiveMode::NonRecursive
		};

		self.inner.watcher().watch(path, recursive).map_err(map_error)?;

		Ok(())
	}

	pub fn unwatch(&mut self, path: &Path) -> Result<()> {
		self.inner.watcher().unwatch(path).map_err(map_error)?;

		Ok(())
	}

	pub fn pause(&mut self) {
		*self.pause_state.write().unwrap() = (true, Instant::now());
	}

	pub fn resume(&mut self) {
		*self.pause_state.write().unwrap() = (false, Instant::now());
		self.wake.try_send(()).ok();
	}

	pub fn receiver(&self) -> Receiver<VfsEvent> {
		self.receiver.clone()
	}

	/// When the debouncer's most recent completed flush pass started. Every
	/// watcher event that reached the debouncer [`DEBOUNCE_TIMEOUT`] before
	/// it is in (or already through) the processor channel
	pub fn last_flush(&self) -> Option<Instant> {
		self.inner.last_flush()
	}

	pub fn delivered_through(&self, cutoff: Instant) -> bool {
		self.inner.delivered_through(cutoff)
	}

	/// Watcher events dropped so far as echoes: they arrived while the
	/// processor was writing (or within [`SYNCBACK_DEBOUNCE_TIME`] after) and
	/// concerned a path it wrote. Events on other paths are held and
	/// delivered, not counted here
	pub fn suppressed(&self) -> u64 {
		self.suppressed.load(Ordering::Relaxed)
	}

	/// Events currently held until the write window closes
	pub fn held(&self) -> usize {
		self.held.lock().unwrap().events.len()
	}

	/// Records a path the processor itself is writing, so the event it causes
	/// is recognized as an echo when held events are released
	pub fn note_self_write(&self, path: &Path) {
		let mut held = self.held.lock().unwrap();
		if held.self_writes.is_empty() {
			self.wake.try_send(()).ok();
		}
		held.self_writes.insert(path.to_owned(), Instant::now());
	}
}

fn map_error(err: notify::Error) -> io::Error {
	match err.kind {
		notify::ErrorKind::Io(err) => err,
		notify::ErrorKind::PathNotFound => io::Error::new(io::ErrorKind::NotFound, err),
		notify::ErrorKind::WatchNotFound => io::Error::new(io::ErrorKind::NotFound, err),
		_ => io::Error::other(err),
	}
}

#[cfg(target_os = "macos")]
fn debounce(event: &DebouncedEvent) -> Option<VfsEvent> {
	match event.kind {
		EventKind::Create(_) => {
			let path = event_path!(event);

			if path.exists() {
				Some(VfsEvent::Create(path))
			} else {
				None
			}
		}
		EventKind::Remove(_) => Some(VfsEvent::Delete(event_path!(event))),
		EventKind::Modify(kind) => match kind {
			ModifyKind::Name(_) => {
				let path = event_path!(event);

				if path.exists() {
					Some(VfsEvent::Create(path))
				} else {
					Some(VfsEvent::Delete(path))
				}
			}
			ModifyKind::Data(kind) => {
				if kind == DataChange::Content {
					Some(VfsEvent::Write(event_path!(event)))
				} else {
					None
				}
			}
			_ => None,
		},
		_ => None,
	}
}

#[cfg(target_os = "linux")]
fn debounce(event: &DebouncedEvent, context: &mut DebounceContext) -> Option<VfsEvent> {
	match event.kind {
		EventKind::Create(_) => {
			let path = event_path!(event);

			context.time = event.time;
			context.path.clone_from(&path);

			Some(VfsEvent::Create(path))
		}
		EventKind::Remove(_) => Some(VfsEvent::Delete(event_path!(event))),
		EventKind::Modify(ModifyKind::Name(mode)) => match mode {
			RenameMode::From => Some(VfsEvent::Delete(event_path!(event))),
			RenameMode::To => Some(VfsEvent::Create(event_path!(event))),
			_ => None,
		},
		EventKind::Access(kind) => {
			if kind == AccessKind::Close(AccessMode::Write) {
				let duration = event.time.duration_since(context.time);
				let path = event_path!(event);

				if duration < DEBOUNCE_TIME && path == context.path {
					return None;
				}

				Some(VfsEvent::Write(path))
			} else {
				None
			}
		}
		_ => None,
	}
}

#[cfg(target_os = "windows")]
fn debounce(event: &DebouncedEvent) -> Option<VfsEvent> {
	match event.kind {
		EventKind::Create(_) => Some(VfsEvent::Create(event_path!(event))),
		EventKind::Remove(_) => Some(VfsEvent::Delete(event_path!(event))),
		EventKind::Modify(_) => Some(VfsEvent::Write(event_path!(event))),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use notify::{
		event::{ModifyKind, RemoveKind},
		Event, EventHandler, WatcherKind,
	};

	struct Events(Box<dyn EventHandler>);

	impl Watcher for Events {
		fn new<F: EventHandler>(handler: F, _: notify::Config) -> notify::Result<Self> {
			Ok(Self(Box::new(handler)))
		}

		fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
			Ok(())
		}

		fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
			Ok(())
		}

		fn kind() -> WatcherKind {
			WatcherKind::NullWatcher
		}
	}

	impl Events {
		fn emit(&mut self, path: &str, kind: EventKind) {
			self.0.handle_event(Ok(Event::new(kind).add_path(path.into())));
		}
	}

	#[test]
	fn held_events_follow_the_last_resume_and_filter_only_self_writes() {
		let mut watcher = VfsDebouncer::new();
		let events = watcher.receiver();
		watcher.pause();
		watcher.note_self_write(Path::new("src/generated"));
		{
			let mut held = watcher.held.lock().unwrap();
			held.events.push(VfsEvent::Write("src/generated/a".into()));
			held.events.push(VfsEvent::Write("src/generated-b".into()));
		}
		watcher.wake.try_send(()).ok();
		assert!(events.recv_timeout(Duration::from_millis(30)).is_err());
		watcher.resume();
		watcher.pause();
		// A timeout armed by the first resume may not leak the edit
		// through a new write window.
		assert_eq!(
			events
				.recv_timeout(SYNCBACK_DEBOUNCE_TIME + Duration::from_millis(30))
				.unwrap_err(),
			RecvTimeoutError::Timeout
		);
		assert_eq!(watcher.held(), 2);
		let resumed = Instant::now();
		watcher.resume();
		let event = events.recv_timeout(Duration::from_secs(3)).unwrap();
		assert!(resumed.elapsed() >= SYNCBACK_DEBOUNCE_TIME);
		assert_eq!(event.path(), Path::new("src/generated-b"));
		assert_eq!(watcher.held(), 0);
		assert_eq!(watcher.suppressed(), 1);
		assert!(events.is_empty());
	}

	#[test]
	fn empty_queues_do_not_acknowledge_an_in_flight_handler() {
		let (entered, pending) = crossbeam_channel::bounded(1);
		let (release, gate) = crossbeam_channel::bounded(1);
		let timeout = Duration::from_secs(5);
		let mut debouncer: Debouncer<Events, _> = new_debouncer_opt(
			Duration::from_millis(35),
			None,
			move |result: DebounceEventResult| {
				let events = result.unwrap();
				entered.send(events).unwrap();
				gate.recv_timeout(timeout).unwrap();
			},
			false,
			NoCache,
			notify::Config::default(),
		)
		.unwrap();
		assert!(debouncer.delivered_through(Instant::now()));
		for _ in 0..2 {
			let watcher = debouncer.watcher();
			watcher.emit("src/old/a", EventKind::Modify(ModifyKind::Any));
			watcher.emit("src/old/b/c", EventKind::Modify(ModifyKind::Any));
			watcher.emit("src/older/a", EventKind::Modify(ModifyKind::Any));
			watcher.emit("src/older/a", EventKind::Modify(ModifyKind::Any));
			watcher.emit("src/old", EventKind::Remove(RemoveKind::Folder));
			let cutoff = Instant::now();
			let events = pending.recv_timeout(timeout).unwrap();
			assert_eq!(events.len(), 2);
			assert_eq!(events[0].paths, vec![PathBuf::from("src/older/a")]);
			assert_eq!(events[1].paths, vec![PathBuf::from("src/old")]);
			assert!(!debouncer.delivered_through(cutoff));
			release.send(()).unwrap();
			while !debouncer.delivered_through(cutoff) {
				assert!(cutoff.elapsed() < timeout);
				std::thread::yield_now();
			}
		}
		debouncer.stop();
	}
}
