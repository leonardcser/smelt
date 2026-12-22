use smelt_term::{kitty, Compositor, Grid, Style};

// A separate test binary keeps the process-wide tmux depth local to this test.
#[test]
fn first_focus_retries_hidden_startup_image_on_unchanged_base() {
    kitty::set_tmux_layers(2);
    let image = kitty::register_image(101, "QUJDRA==".into(), 1, 1).unwrap();
    let mut base = Grid::new(4, 2);
    base.as_mut_slice().set_image_symbol(
        0,
        0,
        &kitty::placeholder_row(0, 1),
        Style::default(),
        &image,
    );
    let mut compositor = Compositor::new(4, 2);
    let uploads = |compositor: &mut Compositor| {
        let frame = compositor.begin_present(&base, 1);
        let mut out = Vec::new();
        compositor.flush_present(&mut out, frame, &base).unwrap();
        out.windows(4).any(|bytes| bytes == b"a=T,")
    };

    // A pane that starts hidden receives no initial focus-lost event.
    assert!(uploads(&mut compositor));
    assert!(!uploads(&mut compositor));
    compositor.set_terminal_focus(true);
    assert!(uploads(&mut compositor));
    assert!(!uploads(&mut compositor));
    compositor.set_terminal_focus(false);
    compositor.set_terminal_focus(true);
    assert!(!uploads(&mut compositor));
}
