use super::*;
use gio::prelude::*;

#[test]
#[ignore = "requires a private session bus"]
fn mpris_controls_and_timeline_follow_session_replacement() {
    let app = gio::Application::builder().application_id(APP_ID).build();
    app.register(gio::Cancellable::NONE).unwrap();
    let player = Player::new(std::rc::Weak::new(), app.dbus_connection());
    assert!(player.mpris.borrow().is_some());

    let mut state = player.state.borrow_mut();
    state.queue = Arc::new(vec!["first.wav".into(), "second.wav".into()]);
    state.track = Some(state.select_track(0));
    state.session = Some(Session::test_track(Mode::Playing));
    drop(state);
    player.refresh_progress();
    assert_eq!(player.status_text(), "Playing · 0:05 / 1:00 · 1 queued");

    let bus = app.dbus_connection().unwrap();
    let call = |interface: &str, method: &str, args: glib::Variant| {
        glib::MainContext::default()
            .block_on(bus.call_future(
                Some(&format!("org.mpris.MediaPlayer2.{APP_ID}")),
                "/org/mpris/MediaPlayer2",
                interface,
                method,
                Some(&args),
                None,
                gio::DBusCallFlags::NONE,
                2000,
            ))
            .unwrap()
    };
    let properties = "org.freedesktop.DBus.Properties";
    let interface = "org.mpris.MediaPlayer2.Player";
    let get = |name: &str| {
        call(properties, "Get", (interface, name).to_variant()).child_get::<glib::Variant>(0)
    };
    assert_eq!(get("Position").get::<i64>(), Some(5_000_000));
    assert_eq!(get("CanPlay").get::<bool>(), Some(true));
    assert_eq!(get("CanGoNext").get::<bool>(), Some(true));
    assert_eq!(get("MinimumRate").get::<f64>(), Some(0.1));
    assert_eq!(get("MaximumRate").get::<f64>(), Some(5.0));
    for (value, expected) in [(5.0, 5.0), (1.24, 1.2), (1.0, 1.0)] {
        call(
            properties,
            "Set",
            (interface, "Rate", value.to_variant()).to_variant(),
        );
        assert_eq!(get("Rate").get::<f64>(), Some(expected));
    }
    for (value, expected) in [(0.5, 0.5), (-0.25, 0.0), (2.0, 1.0)] {
        call(
            properties,
            "Set",
            (interface, "Volume", value.to_variant()).to_variant(),
        );
        assert_eq!(get("Volume").get::<f64>(), Some(expected));
    }

    assert!(player.timeline_active());
    call(interface, "Pause", ().to_variant());
    assert_eq!(get("PlaybackStatus").str(), Some("Paused"));
    assert!(!player.timeline_active());
    call(interface, "Play", ().to_variant());
    assert!(player.timeline_active());
    player.pause();
    call(interface, "Seek", (60_000_000i64,).to_variant());
    assert_eq!(player.state.borrow().navigation_index(), Some(1));
    player.finish_session();
    assert!(player.mode() == Some(Mode::Paused));
    assert_eq!(player.state.borrow().queue_index, Some(1));
    assert!(!player.timeline_active());
    call(interface, "Stop", ().to_variant());
    assert!(!player.timeline_active());
}
