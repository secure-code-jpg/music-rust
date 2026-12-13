use super::*;

#[test]
#[ignore = "requires a Wayland display and a private session bus"]
fn timeline_follows_visibility_and_session_replacement() {
    gtk::gdk::set_allowed_backends("wayland");
    gtk::init().unwrap();
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.register(gio::Cancellable::NONE).unwrap();
    let (window, player) = create_window(&app);
    assert!(player.mpris.borrow().is_some());
    window.present();

    let mut state = player.state.borrow_mut();
    state.queue = vec!["first.wav".into(), "second.wav".into()];
    state.track = Some(state.select_track(0));
    state.session = Some(Session::test_track(Mode::Playing));
    drop(state);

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
    for (value, expected) in [(0.5, 0.5), (-0.25, 0.0), (2.0, 1.0)] {
        call(
            properties,
            "Set",
            (interface, "Volume", value.to_variant()).to_variant(),
        );
        assert_eq!(get("Volume").get::<f64>(), Some(expected));
    }

    player.sync_timeline_timer();
    let timer_id = || {
        player
            .timeline_timer
            .borrow()
            .as_ref()
            .map(glib::SourceId::as_raw)
    };
    for _ in 0..3 {
        let active = timer_id().unwrap();
        player.sync_timeline_timer();
        assert_eq!(timer_id(), Some(active));
        window.set_visible(false);
        assert!(timer_id().is_none());
        player.pause();
        player.play();
        assert!(timer_id().is_none());
        window.present();
    }
    player.pause();
    assert!(timer_id().is_none());
    call(interface, "Seek", (60_000_000i64,).to_variant());
    assert_eq!(player.state.borrow().navigation_index(), Some(1));
    player.finish_session();
    assert!(player.mode() == Some(Mode::Paused));
    assert_eq!(player.state.borrow().queue_index, Some(1));
    assert!(timer_id().is_none());
    call(interface, "Stop", ().to_variant());
    assert!(timer_id().is_none());
    window.close();
}
