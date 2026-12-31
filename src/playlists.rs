//! Private, versioned playlists. NUL separates Unix paths losslessly, including
//! paths containing newlines or non-UTF-8 bytes.
use crate::{APP_ID, MAX_QUEUE_PATH_BYTES, MAX_SELECTION_ITEMS, Player, queue::Source};
use egui::{Button, Key, TextEdit, Ui, vec2};
use gio::glib;
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use std::{
    collections::BTreeSet,
    fs::{DirBuilder, File},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

const HEADER: &[u8] = b"PM1\0";
const LIMIT: usize = HEADER.len() + MAX_QUEUE_PATH_BYTES + MAX_SELECTION_ITEMS;
const MAX_LISTS: usize = 128;
const EXT: &str = ".pmq";
const INVALID: &str = "Invalid or oversized playlist.";
const STORAGE: &str = "Cannot access the playlist directory.";
pub(super) type Result<T> = std::result::Result<T, &'static str>;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn filename(name: &str) -> Result<String> {
    if !valid_name(name) {
        return Err("Choose another playlist name.");
    }
    Ok(format!("{name}{EXT}"))
}

pub(super) struct Store(File);

impl Store {
    pub(super) fn open() -> Result<Self> {
        Self::at(&glib::user_data_dir()).map_err(|_| STORAGE)
    }

    fn at(root: &Path) -> io::Result<Self> {
        if !root.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut dir = File::from(fs::open(root, flags, Mode::empty())?);
        for component in [APP_ID, "playlists"] {
            match fs::mkdirat(&dir, component, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            dir = File::from(fs::openat(
                &dir,
                component,
                flags | OFlags::NOFOLLOW,
                Mode::empty(),
            )?);
            let info = dir.metadata()?;
            if info.uid() != rustix::process::geteuid().as_raw() || info.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(Self(dir))
    }

    fn names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&self.0).map_err(|_| STORAGE)? {
            let entry = entry.map_err(|_| STORAGE)?;
            if matches!(
                entry.file_type(),
                fs::FileType::RegularFile | fs::FileType::Unknown
            ) && let Ok(file) = entry.file_name().to_str()
                && let Some(name) = file.strip_suffix(EXT)
                && valid_name(name)
            {
                if names.len() == MAX_LISTS {
                    return Err("Too many saved playlists.");
                }
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    fn save(&self, name: &str, paths: &[PathBuf], replace: bool) -> Result<()> {
        let dest = filename(name)?;
        if !replace && self.names()?.len() >= MAX_LISTS {
            return Err("128 playlists already saved.");
        }
        if paths.is_empty() || paths.len() > MAX_SELECTION_ITEMS {
            return Err(INVALID);
        }
        let tmp = format!(".{}", glib::uuid_string_random());
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut file = File::from(
            fs::openat(&self.0, &tmp, flags, Mode::RUSR | Mode::WUSR)
                .map_err(|_| "Cannot create playlist.")?,
        );
        let mut write = || -> io::Result<()> {
            let mut buf = io::BufWriter::new(&mut file);
            buf.write_all(HEADER)?;
            let mut left = MAX_QUEUE_PATH_BYTES;
            for path in paths {
                let bytes = path.as_os_str().as_bytes();
                if !path.is_absolute() || bytes.contains(&0) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                left = left
                    .checked_sub(bytes.len())
                    .ok_or(io::ErrorKind::InvalidInput)?;
                buf.write_all(bytes)?;
                buf.write_all(&[0])?;
            }
            buf.flush()?;
            drop(buf);
            file.sync_all()?;
            let flags = if replace {
                RenameFlags::empty()
            } else {
                RenameFlags::NOREPLACE
            };
            fs::renameat_with(&self.0, &tmp, &self.0, &dest, flags)?;
            Ok(())
        };
        if write().is_err() {
            let _ = fs::unlinkat(&self.0, &tmp, AtFlags::empty());
            return Err("Could not save playlist. Check the name and disk space.");
        }
        self.0
            .sync_all()
            .map_err(|_| "Playlist saved but directory sync failed.")
    }

    fn rename(&self, old: &str, new: &str) -> Result<()> {
        let old = filename(old)?;
        let new = filename(new)?;
        fs::renameat_with(&self.0, &old, &self.0, &new, RenameFlags::NOREPLACE)
            .map_err(|_| "Rename failed. Check the name and try again.")?;
        self.0.sync_all().map_err(|_| "Renamed but sync failed.")
    }

    fn delete(&self, names: &BTreeSet<String>) -> Result<()> {
        // Only unlink private playlist entries. Never follow paths in their contents.
        let mut result = Ok(());
        for name in names {
            if fs::unlinkat(&self.0, filename(name)?, AtFlags::empty()).is_err() {
                result = Err("Could not delete all selected playlists.");
            }
        }
        self.0.sync_all().map_err(|_| "Deleted but sync failed.")?;
        result
    }

    pub(super) fn read(&self, name: &str) -> Result<Vec<u8>> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(
            fs::openat(&self.0, filename(name)?, flags, Mode::empty())
                .map_err(|_| "Playlist missing or inaccessible.")?,
        );
        let info = file.metadata().map_err(|_| INVALID)?;
        if !info.is_file() || info.len() > LIMIT as u64 {
            return Err(INVALID);
        }
        let mut bytes = Vec::with_capacity(info.len() as usize);
        file.take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| INVALID)?;
        let records = bytes
            .strip_prefix(HEADER)
            .and_then(|b| b.strip_suffix(&[0]))
            .ok_or(INVALID)?;
        let mut budget = MAX_QUEUE_PATH_BYTES;
        for (index, path) in records.split(|b| *b == 0).enumerate() {
            if index >= MAX_SELECTION_ITEMS || !path.starts_with(b"/") {
                return Err(INVALID);
            }
            budget = budget.checked_sub(path.len()).ok_or(INVALID)?;
        }
        Ok(bytes)
    }
}

pub(super) fn paths(bytes: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    bytes[HEADER.len()..]
        .split(|b| *b == 0)
        .filter(|b| !b.is_empty())
        .map(|b| PathBuf::from(std::ffi::OsStr::from_bytes(b)))
}

enum Action {
    Refresh,
    Save(String, bool, Arc<Vec<PathBuf>>),
    Rename(String, String),
    Delete(BTreeSet<String>),
}

#[derive(Default)]
struct Selection {
    names: BTreeSet<String>,
    rename: Option<String>,
    confirming: bool,
}

impl Selection {
    fn controls(&mut self, ui: &mut Ui) -> Option<Action> {
        let count = self.names.len();
        if self.confirming {
            ui.label(format!("Delete {count} from app?"));
            if ui.button("Delete").clicked() {
                return Some(Action::Delete(self.names.clone()));
            }
            if ui.button("Cancel").clicked() {
                self.confirming = false;
            }
        } else if let Some(draft) = &mut self.rename {
            let width = (ui.available_width() - 126.0).max(0.0);
            ui.add_sized([width, 26.0], TextEdit::singleline(draft).char_limit(96));
            let new = draft.trim();
            let valid = valid_name(new) && !self.names.contains(new);
            if ui.add_enabled(valid, Button::new("Rename")).clicked()
                && let Some(old) = self.names.first()
            {
                return Some(Action::Rename(old.clone(), new.to_owned()));
            }
            if ui.button("Cancel").clicked() {
                self.rename = None;
            }
        } else if count > 0 {
            if count == 1 && ui.button("Rename").clicked() {
                self.rename = self.names.first().cloned();
            }
            if ui.button(format!("Delete ({count})")).clicked() {
                self.confirming = true;
            }
        }
        None
    }
}

#[derive(Default)]
pub(super) struct Panel {
    queue_view: bool,
    selection: Option<Selection>,
    names: Vec<String>,
    name: String,
    message: Option<&'static str>,
}

impl Player {
    pub(super) fn show_playlists(self: &Rc<Self>) {
        if self.busy() {
            return;
        }
        self.playlists.replace(Some(Panel::default()));
        self.update_playlists(Action::Refresh);
    }

    fn update_playlists(self: &Rc<Self>, action: Action) {
        self.storage_busy.set(true);
        let task = gio::spawn_blocking(move || {
            let store = Store::open()?;
            let result = match action {
                Action::Refresh => Ok(None),
                Action::Save(name, replace, paths) => {
                    store.save(&name, &paths, replace).map(|()| Some("Saved"))
                }
                Action::Rename(old, new) => store.rename(&old, &new).map(|()| Some("Renamed")),
                Action::Delete(names) => store.delete(&names).map(|()| Some("Deleted")),
            };
            // Refresh even after partial deletion or a directory sync failure.
            Ok((store.names()?, result))
        });
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = task.await.unwrap_or(Err(STORAGE));
            let Some(player) = weak.upgrade() else { return };
            player.storage_busy.set(false);
            if let Some(panel) = player.playlists.borrow_mut().as_mut() {
                match result {
                    Ok((names, result)) => {
                        panel.names = names;
                        if result.is_ok() && panel.selection.is_none() {
                            panel.name.clear();
                        }
                        panel.selection = None;
                        panel.message = result.unwrap_or_else(Some);
                    }
                    Err(message) => panel.message = Some(message),
                }
            }
            player.redraw();
        });
        self.redraw();
    }

    fn queue_rows(&self, ui: &mut Ui) -> Option<usize> {
        let state = self.state.borrow();
        if state.queue.is_empty() {
            ui.weak("No tracks queued");
            return None;
        }
        let mut play = None;
        let current = state.navigation_index();
        egui::ScrollArea::vertical().id_salt("queue").show_rows(
            ui,
            24.0,
            state.queue.len(),
            |ui, range| {
                for index in range {
                    let title = crate::display_name(&state.queue[index]);
                    let row = Button::new(format!("{}  {title}", index + 1))
                        .truncate()
                        .selected(current == Some(index))
                        .min_size(vec2(ui.available_width(), 24.0));
                    if ui.add(row).clicked() {
                        play = Some(index);
                    }
                }
            },
        );
        play
    }

    pub(super) fn playlist_controls(self: &Rc<Self>, ui: &mut Ui) {
        let mut close = ui.input(|i| i.key_pressed(Key::Escape));
        let mut open = None;
        let mut action = None;
        let mut play = None;
        egui::Frame::NONE.inner_margin(14).show(ui, |ui| {
            let mut panel = self.playlists.borrow_mut();
            let Some(panel) = panel.as_mut() else { return };
            ui.horizontal(|ui| {
                close |= ui.button("Back").clicked();
                ui.selectable_value(&mut panel.queue_view, false, "Saved");
                ui.selectable_value(&mut panel.queue_view, true, "Queue");
                if self.loading() {
                    ui.label("Loading…");
                } else if self.busy() {
                    ui.label("Working…");
                } else if let Some(message) = panel.message {
                    ui.add(egui::Label::new(message).truncate())
                        .on_hover_text(message);
                } else if !panel.name.is_empty() && !valid_name(panel.name.trim()) {
                    ui.label("Choose a shorter or different name.");
                }
            });
            ui.add_space(5.0);
            if panel.queue_view {
                play = self.queue_rows(ui);
                return;
            }
            if !panel.names.is_empty() && !self.busy() {
                ui.horizontal(|ui| {
                    if let Some(selection) = &mut panel.selection {
                        if selection.rename.is_none()
                            && !selection.confirming
                            && ui.button("Done").clicked()
                        {
                            panel.selection = None;
                        } else {
                            action = selection.controls(ui);
                        }
                    } else if ui.button("Select").clicked() {
                        panel.message = None;
                        panel.selection = Some(Selection::default());
                    }
                });
            }
            if panel.selection.is_none() && !self.state.borrow().queue.is_empty() {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 86.0).max(0.0);
                    let field = ui.add_sized(
                        [width, 26.0],
                        TextEdit::singleline(&mut panel.name)
                            .hint_text("Name this queue")
                            .char_limit(96),
                    );
                    if field.changed() {
                        panel.message = None;
                    }
                    let name = panel.name.trim();
                    let replace = panel.names.iter().any(|n| n == name);
                    let label = if replace { "Replace" } else { "Save" };
                    let enabled = !self.busy() && !self.loading() && valid_name(name);
                    let submit = field.lost_focus()
                        && ui.input(|i| {
                            i.modifiers == egui::Modifiers::NONE && i.key_pressed(Key::Enter)
                        });
                    let button = Button::new(label).min_size(vec2(76.0, 26.0));
                    if ui.add_enabled(enabled, button).clicked() || (enabled && submit) {
                        action = Some(Action::Save(
                            name.to_owned(),
                            replace,
                            Arc::clone(&self.state.borrow().queue),
                        ));
                    }
                });
                ui.add_space(5.0);
            }
            if panel.names.is_empty() && !self.busy() {
                ui.weak("No saved playlists");
            }
            egui::ScrollArea::vertical().show_rows(ui, 24.0, panel.names.len(), |ui, range| {
                for name in &panel.names[range] {
                    let selection = panel.selection.as_ref();
                    let selected = selection.is_some_and(|s| s.names.contains(name));
                    let locked = selection.is_some_and(|s| s.confirming || s.rename.is_some());
                    if ui
                        .add_enabled(
                            !self.busy() && !locked,
                            Button::new(name.as_str())
                                .selected(selected)
                                .truncate()
                                .min_size(vec2(ui.available_width(), 24.0)),
                        )
                        .clicked()
                    {
                        if let Some(selection) = &mut panel.selection {
                            if !selection.names.remove(name) {
                                selection.names.insert(name.clone());
                            }
                        } else {
                            open = Some(name.clone());
                        }
                    }
                }
            });
        });
        if close || open.is_some() || play.is_some() {
            self.playlists.take();
            if let Some(name) = open {
                self.load(Source::Saved(name));
            } else if let Some(index) = play {
                self.navigate(index, Some(crate::Mode::Playing));
            }
            self.redraw();
        } else if let Some(action) = action {
            self.update_playlists(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as stdfs, os::unix::fs::symlink};

    #[test]
    fn managing_playlists_preserves_tracks_and_existing_names() {
        let root = std::env::temp_dir().join(format!("plain-music-{}", glib::uuid_string_random()));
        let store = Store::at(&root).unwrap();
        let track = root.join("track.mp3");
        stdfs::write(&track, b"music").unwrap();
        store
            .save("A", std::slice::from_ref(&track), false)
            .unwrap();
        store
            .save("B", &[PathBuf::from("/other.mp3")], false)
            .unwrap();
        assert!(store.rename("A", "B").is_err());
        assert!(store.rename("A", "../escape").is_err());
        store.rename("A", "C").unwrap();
        assert_eq!(store.names().unwrap(), ["B", "C"]);
        assert_eq!(paths(&store.read("C").unwrap()).next(), Some(track.clone()));
        store
            .delete(&BTreeSet::from(["B".into(), "C".into()]))
            .unwrap();
        assert!(store.names().unwrap().is_empty());
        assert_eq!(stdfs::read(track).unwrap(), b"music");
        stdfs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn private_round_trip_preserves_duplicates_and_rejects_unsafe_files() {
        let root = std::env::temp_dir().join(format!("plain-music-{}", glib::uuid_string_random()));
        let store = Store::at(&root).unwrap();
        let folder = root.join(APP_ID).join("playlists");
        let original = [
            PathBuf::from("/run/user/1000/doc/1234/song.flac"),
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/music/line\n\xff.mp3")),
            PathBuf::from("/run/user/1000/doc/1234/song.flac"),
        ];
        store.save("Evening", &original, false).unwrap();
        assert!(store.save("../escape", &original, false).is_err());
        assert!(store.save("Evening", &original[..1], false).is_err());
        assert!(
            store
                .save("Evening", &[PathBuf::from("relative")], true)
                .is_err()
        );
        drop(store);

        let reopened = Store::at(&root).unwrap();
        assert_eq!(reopened.names().unwrap(), ["Evening"]);
        let file = folder.join("Evening.pmq");
        let metadata = file.metadata().unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert!(paths(&reopened.read("Evening").unwrap()).eq(original.iter().cloned()));
        reopened.save("Evening", &original[..1], true).unwrap();
        assert_ne!(metadata.ino(), file.metadata().unwrap().ino());
        assert_eq!(paths(&reopened.read("Evening").unwrap()).count(), 1);

        symlink(&file, folder.join("Link.pmq")).unwrap();
        assert!(reopened.read("Link").is_err());
        stdfs::write(&file, b"PM1\0relative\0").unwrap();
        assert!(reopened.read("Evening").is_err());
        File::create(&file)
            .unwrap()
            .set_len(LIMIT as u64 + 1)
            .unwrap();
        assert!(reopened.read("Evening").is_err());
        stdfs::remove_dir_all(root).unwrap();
    }
}
