//! One producer, one pending replacement, and at most two messages in flight.
use futures_channel::mpsc;
use gio::{glib, prelude::*};
use std::{
    fs,
    future::poll_fn,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    MAX_QUEUE_PATH_BYTES, MAX_SELECTION_ITEMS, Mode, Player,
    playlists::{self, Result, Store},
};

const BATCH: usize = 64;
const CANCELLED: &str = "Selection cancelled.";

pub(super) enum Source {
    Picker(glib::Variant),
    Folder(PathBuf),
    Saved(String),
}

// Decode file URIs without opening files or consulting a filesystem backend.
fn local_path(uri: &str) -> Option<PathBuf> {
    let (path, host) = glib::filename_from_uri(uri).ok()?;
    (path.is_absolute()
        && host
            .as_deref()
            .is_none_or(|h| h.eq_ignore_ascii_case("localhost")))
    .then_some(path)
}

impl Source {
    pub(super) fn folder(uris: &glib::Variant) -> Result<Self> {
        const INVALID: &str = "Choose one local folder.";
        if uris.n_children() != 1 || uris.size() > MAX_QUEUE_PATH_BYTES {
            return Err(INVALID);
        }
        let uri = uris.try_child_value(0).ok_or(INVALID)?;
        uri.str()
            .and_then(local_path)
            .map(Self::Folder)
            .ok_or(INVALID)
    }

    // GApplication can receive Open from another process. Bound the encoded
    // request here, then apply the same decoded path checks as the portal.
    pub(super) fn desktop(files: &[gio::File]) -> Result<Self> {
        if files.is_empty() || files.len() > MAX_SELECTION_ITEMS {
            return Err("Choose between 1 and 2,048 audio files.");
        }
        let mut remaining = 4 * MAX_QUEUE_PATH_BYTES;
        let mut uris = Vec::with_capacity(files.len());
        for file in files {
            if !file.has_uri_scheme("file") {
                return Err("Choose local audio files.");
            }
            let uri = file.uri();
            remaining = remaining
                .checked_sub(uri.len())
                .ok_or("The selection is too large.")?;
            uris.push(uri.as_str().to_variant());
        }
        Ok(Self::Picker(glib::Variant::array_from_iter::<String>(uris)))
    }

    fn quick_first(&self) -> Option<PathBuf> {
        let Self::Picker(uris) = self else {
            return None;
        };
        // Encoded URIs bound the decoded path bytes. Only handle one small
        // URI inline, after both full-selection bounds have been established.
        if uris.n_children() > MAX_SELECTION_ITEMS || uris.size() > MAX_QUEUE_PATH_BYTES {
            return None;
        }
        let first = uris.try_child_value(0)?;
        if first.size() > 4096 {
            return None;
        }
        local_path(first.str()?)
    }
}

enum Message {
    First(PathBuf),
    More(Vec<PathBuf>),
}

struct Producer {
    tx: mpsc::Sender<Message>,
    cancelled: Arc<AtomicBool>,
}

impl Producer {
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.tx.is_closed()
    }

    fn send(&mut self, message: Message) -> Result<()> {
        // Only the producer may block. Closing the receiver releases a blocked sender.
        futures_executor::block_on(poll_fn(|cx| self.tx.poll_ready(cx))).map_err(|_| CANCELLED)?;
        self.tx.start_send(message).map_err(|_| CANCELLED)
    }

    fn publish(&mut self, mut paths: impl Iterator<Item = PathBuf>) -> Result<()> {
        let first = paths
            .next()
            .ok_or("Choose audio files stored on this device.")?;
        self.send(Message::First(first))?;
        self.batches(paths)
    }

    fn batches(&mut self, mut paths: impl Iterator<Item = PathBuf>) -> Result<()> {
        while !self.cancelled() {
            let mut batch = Vec::with_capacity(BATCH);
            batch.extend(paths.by_ref().take(BATCH));
            let last = batch.len() < BATCH;
            if !batch.is_empty() {
                self.send(Message::More(batch))?;
            }
            if last {
                break;
            }
        }
        Ok(())
    }

    // Scan only the selected directory. Validate the whole bounded list before
    // publishing the first track, so a failed scan leaves playback alone.
    fn folder_tracks(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        const READ_ERROR: &str = "Could not read the selected folder.";
        const EXTENSIONS: [&str; 5] = ["mp3", "flac", "ogg", "oga", "wav"];
        let mut tracks = Vec::new();
        let mut budget = MAX_QUEUE_PATH_BYTES;
        for entry in fs::read_dir(dir).map_err(|_| READ_ERROR)? {
            if self.cancelled() {
                return Err(CANCELLED);
            }
            let entry = entry.map_err(|_| READ_ERROR)?;
            let path = entry.path();
            let Some(extension) = path.extension() else {
                continue;
            };
            if !EXTENSIONS
                .iter()
                .any(|ext| extension.eq_ignore_ascii_case(ext))
                || !entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                continue;
            }
            if tracks.len() == MAX_SELECTION_ITEMS {
                return Err("Choose a folder with at most 2,048 tracks.");
            }
            budget = budget
                .checked_sub(path.capacity())
                .ok_or("The folder's paths exceed 4 MiB.")?;
            tracks.push(path);
        }
        if tracks.is_empty() {
            return Err("No supported audio files in this folder.");
        }
        // Every entry has the same parent, so compare the raw names without
        // parsing path components at every comparison.
        tracks.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        Ok(tracks)
    }

    fn run(mut self, source: Source, started: bool) -> Result<()> {
        if self.cancelled() {
            return Ok(());
        }
        match source {
            Source::Folder(dir) => {
                let tracks = self.folder_tracks(&dir)?;
                self.publish(tracks.into_iter())
            }
            Source::Saved(name) => {
                // Validate the entire bounded snapshot before replacing playback.
                let data = Store::open()?.read(&name)?;
                self.publish(playlists::paths(&data))
            }
            Source::Picker(uris) => {
                if uris.n_children() > MAX_SELECTION_ITEMS {
                    return Err("Choose at most 2,048 files at a time.");
                }
                let items = uris
                    .array_iter_str()
                    .map_err(|_| "Invalid file selection.")?;
                if started {
                    return self.batches(items.skip(1).filter_map(local_path));
                }
                let paths = items.filter_map(local_path);
                // Encoded file URIs bound decoded local path lengths. Preflight
                // escaped selections that could otherwise exceed the path budget.
                if uris.size() > MAX_QUEUE_PATH_BYTES {
                    let mut budget = MAX_QUEUE_PATH_BYTES;
                    let mut checked = Vec::with_capacity(uris.n_children());
                    for path in paths {
                        if self.cancelled() {
                            return Ok(());
                        }
                        budget = budget
                            .checked_sub(path.capacity())
                            .ok_or("The selected paths exceed 4 MiB. Choose fewer files.")?;
                        checked.push(path);
                    }
                    self.publish(checked.into_iter())
                } else {
                    self.publish(paths)
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Loader {
    active: Option<Arc<AtomicBool>>,
    pending: Option<Source>,
}

impl Loader {
    fn cancel(&mut self) {
        self.pending = None;
        if let Some(flag) = &self.active {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl Player {
    pub(super) fn busy(&self) -> bool {
        self.storage_busy.get() || self.chooser.borrow().is_some()
    }

    pub(super) fn loading(&self) -> bool {
        self.loader.borrow().active.is_some()
    }

    pub(super) fn cancel_load(&self) {
        self.loader.borrow_mut().cancel();
        let mut state = self.state.borrow_mut();
        state.filling = false;
        state.waiting = None;
    }

    pub(super) fn load(self: &Rc<Self>, source: Source) {
        self.error.set(None);
        if self.loading() {
            // Do not enqueue a blocking task per click. Only the newest request survives.
            self.cancel_load();
            self.loader.borrow_mut().pending = Some(source);
            self.refresh();
            return;
        }
        let first = source.quick_first();
        if matches!(&source, Source::Picker(uris) if uris.n_children() == 1)
            && let Some(path) = first
        {
            // The entire selection passed the inline checks. Audio still opens on its worker.
            self.start_queue(path, false);
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.loader.borrow_mut().active = Some(Arc::clone(&cancelled));
        // futures-channel reserves one extra slot per sender. There is exactly one.
        let (tx, mut rx) = mpsc::channel(1);
        let worker = Producer {
            tx,
            cancelled: Arc::clone(&cancelled),
        };
        let started = first.is_some();
        if let Some(path) = first {
            self.receive(Message::First(path));
        }
        let task = gio::spawn_blocking(move || worker.run(source, started));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let mut received = usize::from(started);
            while let Ok(message) = rx.recv().await {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let Some(player) = weak.upgrade() else { return };
                player.receive(message);
                // Yield immediately after the first track. Limit each subsequent
                // main-loop turn to four batches, even with a fast producer.
                if received % 4 == 0 {
                    glib::timeout_future(Duration::ZERO).await;
                }
                received += 1;
            }
            drop(rx);
            let result = task.await.unwrap_or(Err("Could not load playlist."));
            let Some(player) = weak.upgrade() else { return };
            let loader = player.loader.take();
            if let Some(next) = loader.pending {
                player.load(next);
                return;
            }
            if !cancelled.load(Ordering::Relaxed) {
                let mut state = player.state.borrow_mut();
                state.filling = false;
                if let Err(message) = result {
                    player.error.set(Some(message));
                }
                // Repeated Next requests can run past the actual end of a selection.
                if let Some(advance) = state.waiting.take()
                    && let Some(last) = state.queue.len().checked_sub(1)
                    && state.navigation_index() != Some(last)
                {
                    drop(state);
                    player.navigate(last, advance.mode);
                    return;
                }
            }
            player.refresh();
        });
        self.redraw();
    }

    fn start_queue(self: &Rc<Self>, path: PathBuf, filling: bool) {
        let mut state = self.state.borrow_mut();
        state.queue = Arc::new(vec![path]);
        state.queue_index = None;
        state.skipped = 0;
        state.filling = filling;
        state.waiting = None;
        drop(state);
        self.navigate(0, Some(Mode::Playing));
    }

    fn receive(self: &Rc<Self>, message: Message) {
        match message {
            Message::First(path) => self.start_queue(path, true),
            Message::More(paths) => {
                let mut state = self.state.borrow_mut();
                Arc::make_mut(&mut state.queue).extend(paths);
                let loaded = state.queue.len();
                if let Some(advance) = state.waiting.take_if(|w| w.index < loaded) {
                    drop(state);
                    self.navigate(advance.index, advance.mode);
                } else if self.playlists.borrow().is_some() {
                    self.redraw();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;

    fn channel() -> (Producer, mpsc::Receiver<Message>) {
        let (tx, rx) = mpsc::channel(1);
        (
            Producer {
                tx,
                cancelled: Arc::default(),
            },
            rx,
        )
    }

    #[test]
    fn folder_publishes_only_direct_audio_files_in_filename_order() {
        let dir = std::env::temp_dir().join(format!("plain-music-{}", glib::uuid_string_random()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("album.mp3")).unwrap();
        for file in ["b.FLAC", "a.wav", "cover.jpg", "album.mp3/sub.ogg"] {
            fs::write(dir.join(file), []).unwrap();
        }
        std::os::unix::fs::symlink("a.wav", dir.join("link.wav")).unwrap();
        let (worker, mut rx) = channel();
        let uri = gio::File::for_path(&dir).uri();
        let source = Source::folder(&[uri.as_str()].to_variant()).unwrap();
        worker.run(source, false).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Message::First(p)) if p == dir.join("a.wav")));
        assert!(matches!(rx.try_recv(), Ok(Message::More(paths)) if paths == [dir.join("b.FLAC")]));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn desktop_open_accepts_local_paths_and_bounds_remote_requests() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = OsStr::from_bytes(b"/run/user/1000/doc/abc/a #1-\xff.mp3");
        let file = gio::File::for_path(path);
        let source = Source::desktop(std::slice::from_ref(&file)).unwrap();
        assert_eq!(source.quick_first(), Some(PathBuf::from(path)));
        let player = Player::new(std::rc::Weak::new(), None);
        player.state.borrow_mut().session = Some(Session::without_worker(Mode::Playing));
        player.load(source);
        assert!(!player.loading());
        assert!(!player.can_go_next());
        assert_eq!(*player.state.borrow().queue, [PathBuf::from(path)]);
        assert!(Source::desktop(&[gio::File::for_uri("https://example.invalid/a.mp3")]).is_err());
        assert!(Source::desktop(&vec![file; MAX_SELECTION_ITEMS + 1]).is_err());
    }

    #[test]
    fn first_is_published_before_reading_second() {
        let (mut worker, mut rx) = channel();
        let paths = std::iter::once(PathBuf::from("/one")).chain(std::iter::once_with(|| {
            assert!(
                matches!(rx.try_recv(), Ok(Message::First(p)) if p == std::path::Path::new("/one"))
            );
            PathBuf::from("/two")
        }));
        worker.publish(paths).unwrap();
        assert!(
            matches!(rx.try_recv(), Ok(Message::More(paths)) if paths == [PathBuf::from("/two")])
        );
    }

    #[test]
    fn rejects_over_budget_before_publishing() {
        let long = format!("file://{}", "/directory".repeat(210));
        for uris in [
            vec!["file:///x"; MAX_SELECTION_ITEMS + 1],
            vec![&long; MAX_SELECTION_ITEMS],
        ] {
            let (worker, mut rx) = channel();
            let source = Source::Picker(uris.to_variant());
            assert!(source.quick_first().is_none());
            assert!(worker.run(source, false).is_err());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn full_selection_is_ordered_and_bounded() {
        let (worker, mut rx) = channel();
        let files: Vec<_> = (0..MAX_SELECTION_ITEMS)
            .map(|i| format!("file:///{i}.wav"))
            .collect();
        let task =
            std::thread::spawn(move || worker.run(Source::Picker(files.to_variant()), false));
        let mut count = 0;
        while let Ok(message) = futures_executor::block_on(rx.recv()) {
            let paths = match message {
                Message::First(p) => {
                    assert_eq!(count, 0);
                    vec![p]
                }
                Message::More(paths) => {
                    assert!(count > 0 && (1..=BATCH).contains(&paths.len()));
                    paths
                }
            };
            for path in paths {
                assert_eq!(path, PathBuf::from(format!("/{count}.wav")));
                count += 1;
            }
        }
        task.join().unwrap().unwrap();
        assert_eq!(count, MAX_SELECTION_ITEMS);
    }

    #[test]
    fn navigation_at_batch_boundary_tracks_pause_and_direction() {
        let player = Player::new(std::rc::Weak::new(), None);
        player.state.borrow_mut().session = Some(Session::without_worker(Mode::Playing));
        player.receive(Message::First("/one".into()));
        player.next();
        player.next();
        player.previous();
        player.pause();
        player.next();
        player.receive(Message::More(vec!["/two".into()]));
        assert_eq!(player.state.borrow().navigation_index(), Some(0));
        player.receive(Message::More(vec!["/three".into()]));
        assert_eq!(player.state.borrow().navigation_index(), Some(2));
        assert!(player.mode() == Some(Mode::Paused));
    }

    #[test]
    fn replacement_and_stop_discard_stale_batches() {
        let context = glib::MainContext::default();
        let player = Player::new(std::rc::Weak::new(), None);
        player.state.borrow_mut().session = Some(Session::without_worker(Mode::Playing));
        let full = vec!["file:///old"; MAX_SELECTION_ITEMS].to_variant();
        let wait = |done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(std::time::Instant::now() < deadline);
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        player.load(Source::Picker(full.clone()));
        assert!(player.state.borrow().filling);
        assert_eq!(player.state.borrow().queue.len(), 1);
        player.load(Source::Picker(full.clone()));
        let latest = ["file:///new", "https://example.invalid/x", "file:///new"];
        player.load(Source::Picker(latest.as_slice().to_variant()));
        wait(&|| !player.loading());
        assert_eq!(
            *player.state.borrow().queue,
            [PathBuf::from("/new"), PathBuf::from("/new")]
        );
        player.load(Source::Picker(full));
        player.stop();
        wait(&|| !player.loading());
        assert_eq!(player.state.borrow().queue.len(), 1);
        assert!(player.mode().is_none());
    }
}
