//! FileChooser portal. GIO handles D-Bus, URI decoding and local file paths.
use std::{collections::BTreeMap, rc::Rc};

use gio::{
    DBusCallFlags, DBusSignalFlags,
    glib::{self, Variant, VariantDict, variant::ObjectPath},
    prelude::*,
};

use crate::{MAX_QUEUE_PATH_BYTES, Mode, Player};

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const ROOT: &str = "/org/freedesktop/portal/desktop";
const FAILED: &str = "Could not open the file picker.";

pub(super) struct Request {
    path: String,
    _response: gio::SignalSubscription,
}

impl Player {
    pub(super) fn choose(self: &Rc<Self>, bus: Option<&gio::DBusConnection>) {
        if self.chooser.borrow().is_some() {
            return;
        }
        self.error.set(None);
        let Some((bus, name)) = bus.and_then(|b| Some((b, b.unique_name()?))) else {
            self.error.set(Some(FAILED));
            self.redraw();
            return;
        };

        // Subscribe before calling OpenFile so a fast reply cannot race the subscription.
        let sender = name.trim_start_matches(':').replace('.', "_");
        let token = format!(
            "plain_music_{}",
            glib::uuid_string_random().replace('-', "")
        );
        let path = format!("{ROOT}/request/{sender}/{token}");
        let weak = Rc::downgrade(self);
        let response = bus.subscribe_to_signal(
            Some(DESKTOP),
            Some("org.freedesktop.portal.Request"),
            Some("Response"),
            Some(&path),
            None,
            DBusSignalFlags::NONE,
            move |signal| {
                if let Some(player) = weak.upgrade() {
                    player.picker_response(signal.object_path, signal.parameters);
                }
            },
        );
        *self.chooser.borrow_mut() = Some(Request {
            path: path.clone(),
            _response: response,
        });
        let audio = [
            (1u32, "audio/mpeg"),
            (1, "audio/flac"),
            (1, "audio/ogg"),
            (1, "audio/x-wav"),
            (0, "*.mp3"),
            (0, "*.flac"),
            (0, "*.ogg"),
            (0, "*.oga"),
            (0, "*.wav"),
        ];
        let filters = [
            ("Audio files", audio.as_slice()),
            ("All files", &[(0, "*")][..]),
        ];
        let options = BTreeMap::from([
            ("handle_token", token.to_variant()),
            ("multiple", true.to_variant()),
            ("filters", filters.as_slice().to_variant()),
        ]);
        let weak = Rc::downgrade(self);
        bus.call(
            Some(DESKTOP),
            ROOT,
            "org.freedesktop.portal.FileChooser",
            "OpenFile",
            Some(&("", "Open audio files", options).to_variant()),
            None,
            DBusCallFlags::NONE,
            10_000,
            gio::Cancellable::NONE,
            move |result| {
                let handle = result.ok().and_then(|v| v.get::<(ObjectPath,)>());
                if !handle.is_some_and(|(id,)| id.as_str() == path)
                    && let Some(player) = weak.upgrade()
                {
                    player.picker_response(&path, &().to_variant());
                }
            },
        );
    }

    fn picker_response(self: &Rc<Self>, path: &str, response: &Variant) {
        if self
            .chooser
            .borrow()
            .as_ref()
            .is_none_or(|r| r.path != path)
        {
            return;
        }
        self.chooser.take();
        match self.accept_selection(response) {
            Ok(true) => self.navigate(0, Some(Mode::Playing)),
            Ok(false) => {}
            Err(message) => self.error.set(Some(message)),
        }
        self.redraw();
    }

    fn accept_selection(&self, response: &Variant) -> Result<bool, &'static str> {
        // Allow percent-encoding and portal metadata, but bound the dictionary
        // before converting it and iterate URIs without allocating a second list.
        if response.size() > 4 * MAX_QUEUE_PATH_BYTES {
            return Err("The selection is too large.");
        }
        let (code, results) = response.get::<(u32, VariantDict)>().ok_or(FAILED)?;
        match code {
            1 => return Ok(false),
            0 => {}
            _ => return Err(FAILED),
        }
        let uris = results
            .lookup_value("uris", Some(glib::VariantTy::STRING_ARRAY))
            .ok_or(FAILED)?;
        self.state.borrow_mut().replace_queue(&uris)?;
        Ok(true)
    }
}
