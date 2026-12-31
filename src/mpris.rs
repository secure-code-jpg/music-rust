use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use gio::{
    glib::{self, Variant, variant::ObjectPath},
    prelude::*,
};

use crate::{
    APP_ID, Player,
    audio::{self, Mode, SeekOutcome},
};

const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PATH: &str = "/org/mpris/MediaPlayer2";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const DO_NOT_QUEUE: u32 = 4;

type Properties = BTreeMap<&'static str, Variant>;

const NOTIFIED_PROPERTIES: [&str; 9] = [
    "PlaybackStatus",
    "Metadata",
    "Volume",
    "Rate",
    "CanPlay",
    "CanPause",
    "CanGoNext",
    "CanGoPrevious",
    "CanSeek",
];

pub struct Service {
    connection: gio::DBusConnection,
    registrations: Vec<gio::RegistrationId>,
    name: String,
    last_properties: RefCell<[Variant; NOTIFIED_PROPERTIES.len()]>,
}

impl Service {
    pub fn register(
        connection: gio::DBusConnection,
        player: &Rc<Player>,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(include_str!("mpris.xml"))?;
        let root_interface = node.lookup_interface(ROOT).expect("MPRIS root interface");
        let player_interface = node
            .lookup_interface(PLAYER)
            .expect("MPRIS player interface");

        let root_player = Rc::downgrade(player);
        let root = connection
            .register_object(PATH, &root_interface)
            .method_call(move |_, _, _, _, method, _, call| {
                if method == "Raise" {
                    if let Some(player) = root_player.upgrade() {
                        player.raise();
                    }
                    call.return_value(None);
                } else {
                    unsupported(call);
                }
            })
            .property(|_, _, _, _, name| match name {
                "CanRaise" => true.to_variant(),
                "CanQuit" | "HasTrackList" => false.to_variant(),
                "Identity" => "Plain Music".to_variant(),
                "DesktopEntry" => APP_ID.to_variant(),
                "SupportedUriSchemes" | "SupportedMimeTypes" => Vec::<String>::new().to_variant(),
                _ => unreachable!("Properties are validated by D-Bus introspection"),
            })
            .build()?;

        let weak = Rc::downgrade(player);
        let playback = connection
            .register_object(PATH, &player_interface)
            .method_call({
                let weak = weak.clone();
                move |_, _, _, _, method, parameters, call| {
                    let Some(player) = weak.upgrade() else {
                        unsupported(call);
                        return;
                    };
                    match method {
                        "Play" => player.play(),
                        "Pause" => player.pause(),
                        "PlayPause" => player.toggle(),
                        "Stop" => player.stop(),
                        "Next" => player.next(),
                        "Seek" => {
                            if let Some((offset,)) = parameters.get::<(i64,)>() {
                                let outcome = player
                                    .state
                                    .borrow()
                                    .session
                                    .as_ref()
                                    .map(|session| session.seek_mpris(offset));
                                if outcome == Some(SeekOutcome::PastEnd) {
                                    player.next();
                                }
                            }
                        }
                        "SetPosition" => {
                            if let Some((id, position)) = parameters.get::<(ObjectPath, i64)>() {
                                let state = player.state.borrow();
                                if position >= 0
                                    && id == track_path(state.track_number)
                                    && let Some(session) = &state.session
                                    && session
                                        .duration_ms()
                                        .is_some_and(|ms| position <= micros(ms))
                                {
                                    session.seek(position as u64 / 1_000);
                                }
                            }
                        }
                        "Previous" => player.previous(),
                        _ => {
                            unsupported(call);
                            return;
                        }
                    }
                    call.return_value(None);
                }
            })
            .property({
                let weak = weak.clone();
                move |_, _, _, _, name| {
                    let player = weak.upgrade();
                    match name {
                        "MinimumRate" => audio::rate(audio::MIN_SPEED).to_variant(),
                        "MaximumRate" => audio::rate(audio::MAX_SPEED).to_variant(),
                        "Position" => player.as_ref().map_or(0, |p| position(p)).to_variant(),
                        "CanControl" => player.is_some().to_variant(),
                        name => property(player.as_deref(), name),
                    }
                }
            })
            .set_property(move |_, _, _, _, name, value| {
                let (Some(player), Some(value)) = (weak.upgrade(), value.get::<f64>()) else {
                    return false;
                };
                match name {
                    "Volume" => player.set_volume(value),
                    "Rate" if value == 0.0 => {
                        player.pause();
                        true
                    }
                    "Rate"
                        if (audio::rate(audio::MIN_SPEED)..=audio::rate(audio::MAX_SPEED))
                            .contains(&value) =>
                    {
                        player.set_speed((value * f64::from(audio::NORMAL_SPEED)).round() as u8);
                        true
                    }
                    _ => false,
                }
            })
            .build();

        let playback = match playback {
            Ok(id) => id,
            Err(error) => {
                let _ = connection.unregister_object(root);
                return Err(error);
            }
        };
        let name = format!("{ROOT}.{APP_ID}");
        let registration = connection.call_sync(
            Some(BUS),
            BUS_PATH,
            BUS,
            "RequestName",
            Some(&(&name, DO_NOT_QUEUE).to_variant()),
            Some(glib::VariantTy::new("(u)").expect("valid D-Bus result signature")),
            gio::DBusCallFlags::NONE,
            1_000,
            gio::Cancellable::NONE,
        );
        let owned = registration.and_then(|result| match result.get::<(u32,)>() {
            Some((1 | 4,)) => Ok(()),
            _ => Err(glib::Error::new(
                gio::IOErrorEnum::Exists,
                "The MPRIS bus name is already in use.",
            )),
        });
        if let Err(error) = owned {
            let _ = connection.unregister_object(root);
            let _ = connection.unregister_object(playback);
            return Err(error);
        }
        Ok(Self {
            connection,
            registrations: vec![root, playback],
            name,
            last_properties: RefCell::new(
                NOTIFIED_PROPERTIES.map(|name| property(Some(player), name)),
            ),
        })
    }

    pub fn update(&self, player: &Player) {
        let mut changed = Properties::new();
        for (name, last) in NOTIFIED_PROPERTIES
            .into_iter()
            .zip(self.last_properties.borrow_mut().iter_mut())
        {
            let value = property(Some(player), name);
            if *last != value {
                *last = value.clone();
                changed.insert(name, value);
            }
        }
        if changed.is_empty() {
            return;
        }
        let _ = self.connection.emit_signal(
            None,
            PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            Some(&(PLAYER, changed, Vec::<String>::new()).to_variant()),
        );
    }

    pub fn seeked(&self, ms: u64) {
        let _ = self.connection.emit_signal(
            None,
            PATH,
            PLAYER,
            "Seeked",
            Some(&(micros(ms),).to_variant()),
        );
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        for id in std::mem::take(&mut self.registrations) {
            let _ = self.connection.unregister_object(id);
        }
        if !self.connection.is_closed() {
            let _ = self.connection.call_sync(
                Some(BUS),
                BUS_PATH,
                BUS,
                "ReleaseName",
                Some(&(&self.name,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                250,
                gio::Cancellable::NONE,
            );
        }
    }
}

fn unsupported(call: gio::DBusMethodInvocation) {
    call.return_dbus_error(
        "org.freedesktop.DBus.Error.NotSupported",
        "This action is unavailable. Use the file picker to select audio.",
    );
}

fn property(player: Option<&Player>, name: &str) -> Variant {
    match name {
        "PlaybackStatus" => match player.and_then(Player::mode) {
            Some(Mode::Playing) => "Playing",
            Some(Mode::Paused) => "Paused",
            _ => "Stopped",
        }
        .to_variant(),
        "Metadata" => metadata(player),
        "Volume" => player.map_or(1.0, Player::volume).to_variant(),
        "Rate" => player.map_or(1.0, |p| audio::rate(p.speed())).to_variant(),
        "CanPlay" | "CanPause" => player
            .is_some_and(|p| p.state.borrow().track.is_some())
            .to_variant(),
        "CanGoNext" => player.is_some_and(Player::can_go_next).to_variant(),
        "CanGoPrevious" => player.is_some_and(Player::can_go_previous).to_variant(),
        "CanSeek" => player.is_some_and(Player::can_seek).to_variant(),
        _ => unreachable!("Properties are validated by D-Bus introspection"),
    }
}

fn metadata(player: Option<&Player>) -> Variant {
    let mut metadata = Properties::new();
    if let Some(player) = player {
        let state = player.state.borrow();
        if state.track.is_some() {
            metadata.insert("mpris:trackid", track_path(state.track_number).to_variant());
            metadata.insert(
                "xesam:title",
                player.track_name.borrow().as_str().to_variant(),
            );
            if let Some(duration) = state.duration_ms {
                metadata.insert("mpris:length", micros(duration).to_variant());
            }
        }
    }
    metadata.to_variant()
}

fn position(player: &Player) -> i64 {
    let state = player.state.borrow();
    state
        .session
        .as_ref()
        .filter(|session| session.mode() != Mode::Stopping)
        .and_then(crate::audio::Session::elapsed_ms)
        .map_or(0, micros)
}

fn track_path(number: u64) -> ObjectPath {
    ObjectPath::try_from(format!("{PATH}/Track/{number}")).expect("generated MPRIS track path")
}

fn micros(ms: u64) -> i64 {
    ms.saturating_mul(1_000).min(i64::MAX as u64) as i64
}
