//! One bounded load at a time. Publish the first path independently of the tail.
use futures_channel::oneshot;
use gio::{glib, prelude::*};
use std::{path::PathBuf, rc::Rc, sync::Arc};

use crate::{
    MAX_QUEUE_PATH_BYTES, MAX_SELECTION_ITEMS, Mode, Player,
    playlists::{self, Result, Store},
};

#[derive(Default, Clone, Copy, Eq, PartialEq)]
pub(super) enum Job {
    #[default]
    Idle,
    Storage,
    Opening,
    Cancelled,
    Tail,
    Finishing,
}

pub(super) enum Source {
    Picker(glib::Variant),
    Saved(String),
}

impl Source {
    fn load(self, first: oneshot::Sender<PathBuf>) -> Result<Vec<PathBuf>> {
        match self {
            Self::Saved(name) => {
                let data = Store::open()?.read(&name)?;
                split_queue(playlists::paths(&data), first)
            }
            Self::Picker(uris) => {
                if uris.n_children() > MAX_SELECTION_ITEMS {
                    return Err("Choose at most 2,048 files at a time.");
                }
                let paths = uris.iter().filter_map(|value| {
                    let file = gio::File::for_uri(value.str()?);
                    if !file.has_uri_scheme("file") {
                        return None;
                    }
                    file.path()
                });
                // The encoded file URIs bound decoded path lengths. If escaping
                // could put us over budget, preflight before changing playback.
                if uris.size() > MAX_QUEUE_PATH_BYTES {
                    let mut budget = MAX_QUEUE_PATH_BYTES;
                    let mut checked = Vec::new();
                    for path in paths {
                        budget = budget
                            .checked_sub(path.capacity())
                            .ok_or("The selected paths exceed 4 MiB. Choose fewer files.")?;
                        checked.push(path);
                    }
                    split_queue(checked.into_iter(), first)
                } else {
                    split_queue(paths, first)
                }
            }
        }
    }
}

fn split_queue(
    mut paths: impl Iterator<Item = PathBuf>,
    first: oneshot::Sender<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let head = paths
        .next()
        .ok_or("Choose audio files stored on this device.")?;
    first.send(head).map_err(|_| "Selection cancelled.")?;
    Ok(paths.collect())
}

impl Player {
    pub(super) fn busy(&self) -> bool {
        self.job.get() != Job::Idle || self.chooser.borrow().is_some()
    }

    pub(super) fn load(self: &Rc<Self>, source: Source) {
        if self.busy() {
            return;
        }
        self.job.set(Job::Opening);
        self.error.set(None);
        let (send, receive) = oneshot::channel();
        let task = gio::spawn_blocking(move || source.load(send));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Ok(first) = receive.await {
                let Some(player) = weak.upgrade() else { return };
                if player.job.get() == Job::Cancelled {
                    player.job.set(Job::Idle);
                    player.redraw();
                    return;
                }
                let mut state = player.state.borrow_mut();
                state.queue = Arc::new(vec![first]);
                state.queue_index = None;
                drop(state);
                player.job.set(Job::Tail);
                player.navigate(0, Some(Mode::Playing));
            }
            let result = task.await.unwrap_or(Err("Could not load playlist."));
            let Some(player) = weak.upgrade() else { return };
            match result {
                Ok(rest) => Arc::make_mut(&mut player.state.borrow_mut().queue).extend(rest),
                Err(message) => player.error.set(Some(message)),
            }
            if player.job.replace(Job::Idle) == Job::Finishing {
                player.finish_session();
            } else {
                player.refresh();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_first_before_reading_second() {
        let (tx, mut rx) = oneshot::channel();
        let paths = std::iter::once(PathBuf::from("/one")).chain(std::iter::once_with(|| {
            assert_eq!(rx.try_recv().unwrap(), Some(PathBuf::from("/one")));
            PathBuf::from("/two")
        }));
        assert_eq!(split_queue(paths, tx).unwrap(), [PathBuf::from("/two")]);
    }

    #[test]
    fn picker_rejects_oversized_input_before_publishing() {
        let long = format!("file://{}", "/directory".repeat(210));
        for uris in [
            vec!["file:///x"; MAX_SELECTION_ITEMS + 1],
            vec![&long; MAX_SELECTION_ITEMS],
        ] {
            let (tx, mut rx) = oneshot::channel();
            assert!(Source::Picker(uris.to_variant()).load(tx).is_err());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn picker_publishes_local_paths_in_order() {
        let (tx, mut rx) = oneshot::channel();
        let uris = [
            "https://example.invalid/x",
            "file:///one.wav",
            "file:///two.wav",
        ];
        let tail = Source::Picker(uris.as_slice().to_variant())
            .load(tx)
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), Some(PathBuf::from("/one.wav")));
        assert_eq!(tail, [PathBuf::from("/two.wav")]);
    }
}
