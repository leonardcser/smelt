use super::*;

#[test]
fn notification_fits_unicode_in_terminal_cells() {
    let summary = "besta\u{308}tigt 日本 👩\u{200d}💻";
    let mut app = TestApp::builder().build();
    let width = smelt_buffer::cell_width::text_width_u16(summary) + 7;
    app.set_terminal_size(width, 24);
    app.notify_error(summary.to_owned());
    let text = |app: &mut TestApp| {
        app.render_silent();
        let win = app.notification_win().unwrap();
        let id = app.ui_probe().win(win).unwrap().buf;
        app.ui_probe().buf(id).unwrap().full_text().into_owned()
    };
    assert_eq!(text(&mut app), format!("  × {summary}"));
    app.set_terminal_size(width - 1, 24);
    assert_eq!(text(&mut app), "  × besta\u{308}tigt 日本 …");
}

#[test]
fn timed_notification_expires_after_ttl() {
    let mut app = TestApp::builder().build();

    app.notify_error("transient error".into());
    assert!(app.state().notification.is_some());

    app.feed_one(SourceEvent::Tick(5001));
    app.tick_timers();

    assert!(app.state().notification.is_none());
}

#[test]
fn sticky_notification_waits_for_escape() {
    let mut app = TestApp::builder().with_vim(false).build();

    app.notify_application_error_sticky("quota reached".into());
    let notification = app.state().notification;
    assert!(notification.is_some());

    app.feed_one(SourceEvent::Tick(5001));
    app.tick_timers();
    assert_eq!(app.state().notification, notification);

    app.type_char('x');
    assert_eq!(app.state().notification, notification);

    app.press(KeyCode::Esc);
    assert!(app.state().notification.is_none());
}
