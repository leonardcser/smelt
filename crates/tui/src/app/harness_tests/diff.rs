use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use smelt_test_support::bench;
use std::sync::Arc;

const DIFF_VIEWS: [&str; 3] = ["status", "branch", "history"];

/// A part (`files`, `preview` or `commit`) of the diff view on screen, or of
/// the status view before the first paint.
fn diff_win(app: &TestApp, part: &str) -> Option<WinId> {
    let probe = app.ui_probe();
    let shown = |view: &str| {
        ["files", "preview"].iter().any(|pane| {
            probe
                .named_win(&format!("smelt.diff.{view}.{pane}"))
                .and_then(|win| probe.win(win))
                .and_then(|win| win.viewport)
                .is_some_and(|viewport| viewport.rect.height > 0)
        })
    };
    let view = DIFF_VIEWS
        .into_iter()
        .find(|view| shown(view))
        .unwrap_or("status");
    probe.named_win(&format!("smelt.diff.{view}.{part}"))
}

fn sidebar(app: &TestApp) -> WinId {
    diff_win(app, "files").expect("diff sidebar")
}

fn preview(app: &TestApp) -> WinId {
    diff_win(app, "preview").expect("diff preview")
}

/// Whether every diff viewer window has been released.
fn diff_closed(app: &TestApp) -> bool {
    let probe = app.ui_probe();
    DIFF_VIEWS.into_iter().all(|view| {
        ["files", "preview", "commit"].iter().all(|part| {
            probe
                .named_win(&format!("smelt.diff.{view}.{part}"))
                .is_none()
        })
    }) && probe.named_win("smelt.diff.header").is_none()
}

/// Wait until the first snapshot has loaded, patches included, and `done`.
async fn wait_for_diff(app: &mut TestApp, done: impl Fn(&mut TestApp) -> bool) {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        while app.step_app_event() {}
        app.feed_one(SourceEvent::LuaWakeup);
        app.tick_signals();
        paint_diff(app);
        let loading = app.render_to_frame().rows[0].contains("loading");
        if !loading && done(app) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{}",
            app.render_to_frame().text()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_diff_section(app: &mut TestApp, label: &str) {
    wait_for_diff(app, |app| {
        diff_win(app, "files").is_some_and(|win| {
            app.ui_probe()
                .buf(app.ui_probe().win(win).unwrap().buf)
                .unwrap()
                .lines()
                .iter()
                .any(|line| {
                    line.strip_prefix(label)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(' '))
                })
        })
    })
    .await;
}

fn open_fixture(app: &mut TestApp, lines: usize) {
    assert!(app.run_lua(&format!(r#"
        local patch = 'diff --git a/first.rs b/first.rs\n@@ -0,0 +1,{lines} @@\n'
          .. string.rep('+abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789\n', {lines})
          .. 'diff --git a/last.rs b/last.rs\n@@ -1 +1 @@\n-old\n+last change\n'
        smelt.git.diff = function() return {{ root = '.', diff = smelt.diff.parse(patch) }} end
        smelt.cmd.run('diff')
    "#)));
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("first.rs"),
        "{frame}\nLua messages: {:?}",
        app.tui
            .lua
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap()
            .entries()
    );
    assert_eq!(
        app.ui_probe()
            .win(preview(app))
            .unwrap()
            .row_source()
            .unwrap()
            .snapshot()
            .total_rows,
        lines as u64 + 8
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_tabs_switch_by_title_click_and_tab_and_branch_is_up_to_date_on_main() {
    let (dir, _) = committed_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff --branch");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame()
            .text()
            .contains("up to date with main")
    })
    .await;
    // Dragging from a tab resizes the page without activating that tab.
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let (x, y) = title_position(&mut app, "history");
    app.mouse(Down(Left), (x, y));
    app.mouse(Drag(Left), (x, 6));
    app.mouse(Up(Left), (x, 6));
    assert_eq!(title_position(&mut app, "history").1, 6);
    assert!(app
        .render_to_frame()
        .text()
        .contains("up to date with main"));
    click_title(&mut app, "history");
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("initial version")
    })
    .await;
    app.press(KeyCode::Tab);
    wait_for_diff(&mut app, |app| {
        let frame = app.render_to_frame().text();
        frame.contains("working tree clean") && frame.contains("r refresh")
    })
    .await;
    app.press_mod(KeyCode::BackTab, KeyModifiers::SHIFT);
    paint_diff(&mut app);
    assert!(app.render_to_frame().text().contains("initial version"));
    click_title(&mut app, "branch");
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("up to date with main"), "{frame}");
    assert!(!frame.contains("initial version"), "{frame}");
    // Each tab takes clicks on its padding, up to the cell of the next one.
    let (x, y) = title_position(&mut app, "history");
    let (first, last) = (x - 2, x + 6);
    for (cell, shown) in [
        (last, "initial version"),
        (first - 1, "up to date with main"),
        (first, "initial version"),
        (first - 1, "up to date with main"),
        (last + 1, "up to date with main"),
    ] {
        click_at(&mut app, (cell, y));
        paint_diff(&mut app);
        let frame = app.render_to_frame().text();
        assert!(frame.contains(shown), "cell {cell}:\n{frame}");
    }
}

/// With the prompt in Vim Insert mode, Esc still closes the viewer through
/// its own binding, and the next viewer switches tabs and loads its lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn esc_from_vim_insert_prompt_closes_the_viewer_for_a_clean_reopen() {
    let (dir, _) = committed_repo();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_vim(true)
        .build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("working tree clean")
    })
    .await;
    app.press(KeyCode::Esc);
    paint_diff(&mut app);
    assert!(diff_closed(&app), "{}", app.render_to_frame().text());

    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("working tree clean")
    })
    .await;
    app.press(KeyCode::Tab);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame()
            .text()
            .contains("up to date with main")
    })
    .await;
}

/// A refresh reloads every view: History shows a commit made outside the
/// viewer after Status was refreshed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_reloads_lists_loaded_before_it() {
    let (dir, git) = committed_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff --history");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("initial version")
    })
    .await;
    app.press(KeyCode::Tab);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("working tree clean")
    })
    .await;

    std::fs::write(dir.path().join("file.rs"), "changed\n").unwrap();
    git(&["commit", "-qam", "outside work"]);
    app.type_char('r');
    app.press_mod(KeyCode::BackTab, KeyModifiers::SHIFT);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("outside work")
    })
    .await;
}

/// `/diff -- PATH` shows only changes there and names the paths in the
/// header; flags that pick two views report an error and open nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_paths_limit_the_view_and_conflicting_views_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
    };
    git(&["init", "-qb", "main"]);
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/kept.rs"), "kept\n").unwrap();
    std::fs::write(dir.path().join("away.rs"), "away\n").unwrap();

    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 30);
    app.run_lua_result("smelt.cmd.run('diff', {'--history', '--branch'})")
        .unwrap();
    app.settle_lua();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("/diff: --history and --branch do not go together"),
        "{frame}"
    );
    assert!(diff_win(&app, "files").is_none());

    app.run_lua_result("smelt.cmd.run('diff', {'--', 'src'})")
        .unwrap();
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("kept.rs")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(frame.contains("-- src"), "{frame}");
    assert!(!frame.contains("away.rs"), "{frame}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_switches_repositories_and_stages_only_in_the_selected_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b] = ["frontend", "backend"].map(|name| {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&path)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        std::fs::write(path.join("main.rs"), format!("{name}_contents\n")).unwrap();
        path
    });
    let mut app = TestApp::builder().with_cwd(&a).build();
    app.set_terminal_size(120, 30);
    app.run_config_lua("assert(smelt.workspace.attach('../backend')); smelt.cmd.run('diff')")
        .unwrap();
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("frontend_contents")
    })
    .await;
    app.press_mod(KeyCode::Char('j'), KeyModifiers::ALT);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("backend_contents")
    })
    .await;
    app.type_char('s');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains(" staged 1")
    })
    .await;
    let index = |root: &std::path::Path| {
        std::process::Command::new("git")
            .current_dir(root)
            .arg("ls-files")
            .output()
            .unwrap()
            .stdout
    };
    assert_eq!(index(&b), b"main.rs\n");
    assert!(index(&a).is_empty());
    app.press_mod(KeyCode::Char('k'), KeyModifiers::ALT);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("frontend_contents")
    })
    .await;
    app.type_char('q');
    assert!(diff_closed(&app));
}

/// `/diff main..feature` reviews a branch that is not checked out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_range_reviews_a_branch_against_a_base_without_checkout() {
    let (dir, git) = committed_repo();
    git(&["switch", "-qc", "feature"]);
    std::fs::write(dir.path().join("file.rs"), "feature\n").unwrap();
    git(&["commit", "-qam", "feature work"]);
    git(&["switch", "-q", "main"]);

    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff main..feature");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("main...feature")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(frame.contains("commits 1"), "{frame}");
    assert!(frame.contains("feature work"), "{frame}");
    assert!(!frame.contains("initial version"), "{frame}");
}

fn title_position(app: &mut TestApp, label: &str) -> (u16, u16) {
    let frame = app.render_to_frame().text();
    let (row, line) = frame
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(" status  branch  history "))
        .expect("view switcher");
    let column = line[..line.find(label).unwrap()].chars().count();
    (column as u16 + 1, row as u16)
}

fn click_title(app: &mut TestApp, label: &str) {
    let at = title_position(app, label);
    click_at(app, at);
}

fn click_at(app: &mut TestApp, at: (u16, u16)) {
    app.mouse(MouseEventKind::Down(MouseButton::Left), at);
    app.mouse(MouseEventKind::Up(MouseButton::Left), at);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_status_enter_opens_selected_unpushed_commit_and_backspace_restores_cursor() {
    let (dir, git) = committed_repo();
    git(&["branch", "base"]);
    git(&["branch", "--set-upstream-to=base"]);
    for name in ["older.rs", "newer.rs"] {
        std::fs::write(dir.path().join(name), "added\n").unwrap();
        git(&["add", name]);
        git(&["commit", "-qm", "add file"]);
    }

    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unpushed to base 2").await;
    app.type_char('G');
    paint_diff(&mut app);
    let files = sidebar(&app);
    let selected = app.ui_probe().win(files).unwrap().cursor_abs_row();
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "changes 1").await;
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("older.rs") && !frame.contains("newer.rs"),
        "{frame}"
    );
    app.press(KeyCode::Backspace);
    wait_for_diff_section(&mut app, "unpushed to base 2").await;
    assert_eq!(
        app.ui_probe().win(files).unwrap().cursor_abs_row(),
        selected
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_rejected_push_rebases_onto_remote_commits_before_pushing() {
    let dir = tempfile::tempdir().unwrap();
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let origin = dir.path().join("origin.git");
    git(
        dir.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    let clone = |name: &str| {
        let path = dir.path().join(name);
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), name]);
        git(&path, &["config", "user.name", name]);
        git(&path, &["config", "user.email", "test@example.invalid"]);
        path
    };
    let (work, other) = (clone("work"), clone("other"));
    std::fs::write(work.join("ours"), "base\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "base"]);
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    git(&other, &["pull", "-q", "origin", "main"]);
    std::fs::write(other.join("theirs"), "theirs\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", "their commit"]);
    git(&other, &["push", "-q", "origin", "main"]);
    std::fs::write(work.join("ours"), "ours\n").unwrap();
    git(&work, &["commit", "-qam", "our commit"]);

    let mut app = TestApp::builder().with_cwd(&work).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unpushed to origin/main 1").await;
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("our commit +1 -1")
    })
    .await;
    app.type_char('p');
    wait_for_diff(&mut app, |app| {
        let frame = app.render_to_frame().text();
        frame.contains("push rejected, remote has new commits  r rebase + push  f force  n cancel")
    })
    .await;
    app.type_char('r');
    let log = || git(&origin, &["log", "--format=%s", "main"]);
    wait_for_diff(&mut app, |_| log().lines().count() == 3).await;
    assert_eq!(
        log(),
        "our commit\ntheir commit\nbase",
        "nothing is dropped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_workspace_reviews_branch_history_and_preserves_changes() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "review tester"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(dir.path().join("file.rs"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "initial version"]);
    git(&["checkout", "-qb", "feature"]);
    std::fs::write(dir.path().join("file.rs"), "committed version\nextra\n").unwrap();
    git(&["commit", "-qam", "feature revision"]);
    let linked = dir.path().join("linked");
    git(&[
        "worktree",
        "add",
        "--detach",
        linked.to_str().unwrap(),
        "HEAD",
    ]);
    std::fs::write(linked.join("file.rs"), "working version\n").unwrap();
    let mut app = TestApp::builder().with_cwd(&linked).build();
    app.set_terminal_size(140, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("working version")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("snapshot"), "{frame}");
    assert!(!frame.contains("Alt-1/2/3"), "{frame}");
    assert!(!frame.contains("Commit ID or revision"), "{frame}");
    app.press_mod(KeyCode::Char('2'), KeyModifiers::ALT);
    wait_for_diff(&mut app, |app| {
        let frame = app.render_to_frame().text();
        frame.contains("commits 1")
            && frame.contains("committed version")
            && frame.contains("feature revision +2 -1")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(frame.contains(" status  branch  history "), "{frame}");
    assert!(!frame.contains("working version"), "{frame}");
    let id = git(&["rev-parse", "HEAD"]);
    assert!(
        frame.contains(&format!("{} feature revision", &id[..7])),
        "{frame}"
    );
    insta::assert_snapshot!(
        "git_workspace_branch",
        frame
            .replace(&id[..8], "abcdef01")
            .replace(&id[..7], "abcdef0")
    );
    app.set_terminal_size(88, 28);
    paint_diff(&mut app);
    let narrow = app.render_to_frame().text();
    assert!(
        narrow.contains(&format!("{} feature revision", &id[..7])),
        "{narrow}"
    );
    app.set_terminal_size(140, 40);
    paint_diff(&mut app);
    app.type_char('j');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("review tester")
            && app.render_to_frame().text().contains("committed version")
    })
    .await;
    app.press(KeyCode::Enter);
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("changes 1"), "{frame}");
    assert!(!frame.contains("unstaged"), "{frame}");
    app.type_char('s');
    assert!(git(&[
        "-C",
        linked.to_str().unwrap(),
        "diff",
        "--cached",
        "--name-only"
    ])
    .is_empty());
    app.press(KeyCode::Backspace);
    paint_diff(&mut app);
    assert!(app.render_to_frame().text().contains("feature revision"));
    app.press_mod(KeyCode::Char('3'), KeyModifiers::ALT);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("initial version")
    })
    .await;
    app.press_mod(KeyCode::Char('1'), KeyModifiers::ALT);
    paint_diff(&mut app);
    assert!(app.render_to_frame().text().contains("working version"));
    app.press_mod(KeyCode::Char('r'), KeyModifiers::ALT);
    paint_diff(&mut app);
    let input = app.ui_probe().named_win("smelt.diff.revision").unwrap();
    assert_eq!(
        app.ui_probe().focus(),
        Some(input),
        "revision field must receive focus"
    );
    let frame = app.render_to_frame();
    let input_row = frame
        .rows
        .iter()
        .position(|row| row.starts_with(" commit id or revision"))
        .unwrap();
    assert!(frame.rows[input_row - 1].starts_with(" revision "));
    assert!(frame.rows[input_row + 1].starts_with('─'));
    app.press(KeyCode::Esc);
    paint_diff(&mut app);
    assert!(!diff_closed(&app));
    assert!(app
        .ui_probe()
        .win(input)
        .unwrap()
        .viewport
        .is_none_or(|viewport| viewport.rect.height == 0));
    app.press_mod(KeyCode::Char('r'), KeyModifiers::ALT);
    paint_diff(&mut app);
    app.type_text("feature");
    assert_eq!(
        app.ui_probe()
            .buf(app.ui_probe().win(input).unwrap().buf)
            .unwrap()
            .lines(),
        vec!["feature"],
        "revision field must accept text without triggering review shortcuts"
    );
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("first parent")
            && app.render_to_frame().text().contains("base")
    })
    .await;
    assert!(app
        .ui_probe()
        .win(input)
        .unwrap()
        .viewport
        .is_none_or(|viewport| viewport.rect.height == 0));
    assert!(git(&[
        "-C",
        linked.to_str().unwrap(),
        "diff",
        "--cached",
        "--name-only"
    ])
    .is_empty());
    app.press_mod(KeyCode::Char('b'), KeyModifiers::ALT);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().focus(), Some(input));
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("commits 1")
            && app.render_to_frame().text().contains("committed version")
    })
    .await;
    app.type_char('q');
    assert!(diff_closed(&app));
}

#[test]
fn diff_plugin_continuous_navigation_horizontal_scroll_sidebar_and_close() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 1000);
    let win = preview(&app);
    let total = app
        .ui_probe()
        .win(win)
        .unwrap()
        .row_source()
        .unwrap()
        .snapshot()
        .total_rows;
    assert_eq!(total, 1008);
    let buf = app.ui_probe().win(win).unwrap().buf;
    assert!(app.ui_probe().buf(buf).unwrap().line_count() < 30);

    focus_pane(&mut app, win);
    app.type_char('G');
    let frame = app.render_to_frame().text();
    assert!(frame.contains("last change"), "{frame}");
    assert!(app.ui_probe().win(win).unwrap().scroll_top() > 980);
    app.dispatch_ui_window_events(false);
    let sidebar = sidebar(&app);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_row(), 2);
    app.type_text("gg");
    app.render_silent();
    app.dispatch_ui_window_events(false);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), 0);
    app.type_char('L');
    app.render_silent();
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, 4);
    app.type_char('H');
    app.render_silent();
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, 0);
    switch_pane(&mut app);
    app.type_char('j');
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("last change"), "{frame}");
    app.press(KeyCode::Esc);
    assert!(diff_closed(&app));
}

fn click_diff_row(app: &mut TestApp, win: WinId, row: u16) {
    let rect = app.ui_probe().win(win).unwrap().viewport.unwrap().rect;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        // Match the terminal loop: observe native focus before flushing Lua callbacks.
        app.tui.dispatch_terminal_event(Event::Mouse(MouseEvent {
            kind,
            row: rect.y + row,
            column: rect.x + 3,
            modifiers: KeyModifiers::NONE,
        }));
        app.dispatch_ui_window_events(false);
        app.render_silent();
    }
    app.render_silent();
}

/// Column and a row of the divider between the file tree and the preview.
fn diff_divider(app: &TestApp) -> (u16, u16) {
    let probe = app.ui_probe();
    let rect = probe.win(preview(app)).unwrap().viewport.unwrap().rect;
    (rect.x - 1, rect.y + 4)
}

/// Moves or presses the mouse at a place, and paints what that shows.
fn point_at_diff(app: &mut TestApp, kind: MouseEventKind, (column, row): (u16, u16)) {
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind,
        row,
        column,
        modifiers: KeyModifiers::NONE,
    })));
    paint_diff(app);
}

fn drag_diff_divider(app: &mut TestApp, delta: i16) {
    let (column, row) = diff_divider(app);
    let moved = (column.saturating_add_signed(delta), row);
    point_at_diff(app, MouseEventKind::Down(MouseButton::Left), (column, row));
    point_at_diff(app, MouseEventKind::Drag(MouseButton::Left), moved);
    point_at_diff(app, MouseEventKind::Up(MouseButton::Left), moved);
}

#[test]
fn diff_split_drag_preserves_selection_and_scroll() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 32);
    open_fixture(&mut app, 1000);
    let win = preview(&app);
    let sidebar = sidebar(&app);
    focus_pane(&mut app, win);
    app.type_text("500G");
    app.type_char('L');
    paint_diff(&mut app);
    let width = app
        .ui_probe()
        .win(sidebar)
        .unwrap()
        .viewport
        .unwrap()
        .rect
        .width;
    let cursor = app.ui_probe().win(win).unwrap().cursor_abs_row();
    let scroll = app.ui_probe().win(win).unwrap().scroll_top();
    let selected = app.ui_probe().win(sidebar).unwrap().cursor_abs_row();
    let left = app.ui_probe().win(win).unwrap().scroll_left;
    assert!(left > 0);
    drag_diff_divider(&mut app, 12);
    assert_eq!(
        app.ui_probe()
            .win(sidebar)
            .unwrap()
            .viewport
            .unwrap()
            .rect
            .width,
        width + 12,
        "dragging the shared border should grow the sidebar"
    );
    assert_eq!(app.ui_probe().focus(), Some(win));
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), cursor);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), scroll);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, left);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        selected
    );
    for focus in [sidebar, win] {
        if app.ui_probe().focus() != Some(focus) {
            switch_pane(&mut app);
        }
        let before = app
            .ui_probe()
            .win(focus)
            .unwrap()
            .viewport
            .unwrap()
            .rect
            .width;
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.type_char('>');
        paint_diff(&mut app);
        assert_eq!(
            app.ui_probe()
                .win(focus)
                .unwrap()
                .viewport
                .unwrap()
                .rect
                .width,
            before + 4
        );
        assert_eq!(app.ui_probe().focus(), Some(focus));
        app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        app.type_char('<');
        paint_diff(&mut app);
        assert_eq!(
            app.ui_probe()
                .win(focus)
                .unwrap()
                .viewport
                .unwrap()
                .rect
                .width,
            before
        );
        assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), cursor);
        assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), scroll);
        assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, left);
    }
    app.type_char('r');
    app.drive_lua_tasks();
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe()
            .win(sidebar)
            .unwrap()
            .viewport
            .unwrap()
            .rect
            .width,
        width + 12
    );
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), cursor);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, left);
}

#[test]
fn diff_sidebar_counts_follow_labels_when_resized() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 32);
    open_fixture(&mut app, 1000);
    for delta in [0, 12, -12] {
        drag_diff_divider(&mut app, delta);
        let frame = app.render_to_frame().text();
        for label in ["unstaged 2 +1001 -1", "M first.rs +1000", "M last.rs +1 -1"] {
            assert!(frame.contains(label), "missing {label:?}:\n{frame}");
        }
    }
}

#[test]
fn diff_narrow_terminal_shows_one_pane_at_a_time() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 18);
    app.run_lua_result(
        r#"
       smelt.ui.configure('diff', {width = 60})
       smelt.ui.source('diff', 'root', function(ctx)
           compact = ctx.data.compact and ctx.data.width == 60 and ctx.data.focus
           return ctx.next()
       end)
    "#,
    )
    .unwrap();
    open_fixture(&mut app, 1);
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("abcdefghijklmnopqrstuvwxyz"), "{frame}");
    for label in ["unstaged 2 +2 -1", "M first.rs +1", "M last.rs +1 -1"] {
        assert!(frame.contains(label), "missing {label:?}:\n{frame}");
    }
    app.press_mod(KeyCode::Char('w'), KeyModifiers::ALT);
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("abcdefghijklmnopqrstuvwxyz"), "{frame}");
    assert!(!frame.contains("unstaged 2"), "{frame}");
    app.run_lua_result("assert(compact == 'preview')").unwrap();
}

#[test]
fn diff_file_click_jumps_from_preview_and_repeated_click_returns_to_header() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let sidebar = sidebar(&app);
    let win = preview(&app);
    click_diff_row(&mut app, sidebar, 2);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 104);
    assert!(app.render_to_frame().text().contains("last change"));
    switch_pane(&mut app);
    app.type_char('G');
    app.render_silent();
    app.dispatch_ui_window_events(false);
    click_diff_row(&mut app, sidebar, 2);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 104);
}

#[test]
fn diff_preview_order_matches_tree_and_scroll_moves_selection_forward() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        local patches = {}
        for _, path in ipairs({'README.md', 'src/z.rs', 'tests/test.rs', 'src/nested/b.rs', 'src/nested/a.rs'}) do
            patches[#patches + 1] = 'diff --git a/' .. path .. ' b/' .. path .. '\n@@ -0,0 +1,40 @@\n'
                .. string.rep('+content\n', 40)
        end
        smelt.git.diff = function() return {diff = smelt.diff.parse(table.concat(patches))} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let win = preview(&app);
    let sidebar = sidebar(&app);
    let source = Arc::clone(app.ui_probe().win(win).unwrap().row_source().unwrap());
    focus_pane(&mut app, win);
    for (index, (path, tree_row)) in [
        ("src/nested/a.rs", 3),
        ("src/nested/b.rs", 4),
        ("src/z.rs", 5),
        ("tests/test.rs", 7),
        ("README.md", 8),
    ]
    .into_iter()
    .enumerate()
    {
        let row = index as u64 * 44;
        assert!(
            source.rows(row..row + 1, app.ui_probe().theme())[0]
                .text
                .contains(path),
            "preview order diverges at {path}"
        );
        app.type_text(&format!("{}G", row + 1));
        paint_diff(&mut app);
        assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_row(), tree_row);
    }
}

#[test]
fn diff_preview_cursor_follows_file_boundaries_without_scrolling() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    let files = sidebar(&app);
    focus_pane(&mut app, win);
    app.type_char('G');
    paint_diff(&mut app);
    let top = app.ui_probe().win(win).unwrap().scroll_top();
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 2);
    for (keys, row, file) in [("6k", 101, 1), ("3j", 104, 2)] {
        app.type_text(keys);
        paint_diff(&mut app);
        let preview = app.ui_probe().win(win).unwrap();
        assert_eq!(preview.cursor_abs_row(), row);
        assert_eq!(preview.scroll_top(), top);
        assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), file);
    }
}

/// Open a patch of `src/a.rs`, `src/b.rs`, `src/c.rs` and `z.rs`, 40 lines
/// each, with the file list focused, recording staged files in `staged`.
fn open_folder_fixture(app: &mut TestApp) -> (WinId, WinId) {
    app.set_terminal_size(110, 28);
    app.run_lua_result(
        r#"
        local patches = {}
        for _, path in ipairs({'src/a.rs', 'src/b.rs', 'src/c.rs', 'z.rs'}) do
            patches[#patches + 1] = 'diff --git a/' .. path .. ' b/' .. path .. '\n@@ -0,0 +1,40 @@\n'
                .. string.rep('+content\n', 40)
        end
        smelt.git.diff = function() return {root = '.', diff = smelt.diff.parse(table.concat(patches))} end
        staged = {}
        smelt.git.stage = function(_, sel)
            staged[#staged + 1] = sel.files[1] .. '-' .. sel.files[2]
            return true
        end
        smelt.cmd.run('diff')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(app);
    let files = sidebar(app);
    focus_pane(app, files);
    (files, preview(app))
}

/// Wheel the preview down until it reads past `row`.
fn wheel_preview_past(app: &mut TestApp, win: WinId, row: u64) {
    for _ in 0..100 {
        if app.ui_probe().win(win).unwrap().scroll_top() > row {
            return;
        }
        wheel_diff(app, win, true);
    }
    panic!("the preview never scrolled past row {row}");
}

// Sidebar rows: 0 section, 1 src, 2-4 its files, 5 z.rs. Each file takes 44
// preview rows.
#[test]
fn diff_wheel_over_the_preview_moves_the_focused_file_list_along() {
    let mut app = TestApp::builder().build();
    let (files, win) = open_folder_fixture(&mut app);
    let selected = |app: &TestApp| app.ui_probe().win(files).unwrap().cursor_abs_row();
    assert_eq!(selected(&app), 2);

    wheel_preview_past(&mut app, win, 44);
    assert_eq!(selected(&app), 3);
    assert_eq!(app.ui_probe().focus(), Some(files));
    for _ in 0..20 {
        wheel_diff(&mut app, win, false);
    }
    assert_eq!(selected(&app), 2);

    // Keys go on from the file being read.
    wheel_preview_past(&mut app, win, 44);
    app.type_char('j');
    paint_diff(&mut app);
    assert_eq!(selected(&app), 4);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), 88);

    // A question about one file ends when another one is selected.
    app.type_char('X');
    assert!(app.render_to_frame().text().contains("discard changes"));
    wheel_preview_past(&mut app, win, 132);
    assert_eq!(selected(&app), 5);
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("discard changes"), "{frame}");
}

#[test]
fn diff_wheel_over_the_preview_keeps_a_file_list_selection() {
    let mut app = TestApp::builder().build();
    let (files, win) = open_folder_fixture(&mut app);
    app.type_text("Vj");
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 3);
    wheel_preview_past(&mut app, win, 132);
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 3);
    app.type_char('s');
    app.drive_lua_tasks();
    app.run_lua_result("assert(table.concat(staged, ' ') == '1-2', table.concat(staged, ' '))")
        .unwrap();
}

#[test]
fn diff_stage_after_scrolling_into_a_closed_folder_acts_on_the_highlighted_folder() {
    let mut app = TestApp::builder().build();
    let (files, win) = open_folder_fixture(&mut app);
    // Close `src`, then go to `z.rs` below it.
    app.type_char('k');
    app.press(KeyCode::Enter);
    app.type_char('j');
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 2);
    for _ in 0..10 {
        wheel_diff(&mut app, win, false);
    }
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 1);
    app.type_char('s');
    app.drive_lua_tasks();
    app.run_lua_result("assert(table.concat(staged, ' ') == '1-3', table.concat(staged, ' '))")
        .unwrap();
}

#[test]
fn diff_ctrl_j_k_select_files_from_either_pane_without_changing_focus() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    let sidebar = sidebar(&app);
    for focus in [win, sidebar] {
        if app.ui_probe().focus() != Some(focus) {
            switch_pane(&mut app);
        }
        for (key, expected) in [('j', 1), ('j', 1), ('k', 0), ('k', 0)] {
            app.press_mod(KeyCode::Char(key), KeyModifiers::CONTROL);
            paint_diff(&mut app);
            assert_eq!(app.ui_probe().focus(), Some(focus));
            assert_eq!(
                app.ui_probe().win(sidebar).unwrap().cursor_row(),
                expected + 1
            );
            assert_eq!(
                app.ui_probe().win(win).unwrap().cursor_abs_row(),
                expected * 104,
                "ctrl-{key}, focus={focus:?}, preview={win:?}: {}",
                app.render_to_frame().text()
            );
        }
    }
}

#[test]
fn diff_motion_back_after_a_file_jump_keeps_the_panes_on_one_file() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    let sidebar = sidebar(&app);
    focus_pane(&mut app, win);
    // One key batch: the jump moves both panes, then `gg` returns the
    // preview to where the last frame left it.
    app.feed_batch([
        key_press(KeyCode::Char('j'), KeyModifiers::CONTROL),
        key_press(KeyCode::Char('g'), KeyModifiers::NONE),
        key_press(KeyCode::Char('g'), KeyModifiers::NONE),
    ]);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 0);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_row(),
        1,
        "the file list follows the preview back to first.rs:\n{}",
        app.render_to_frame().text()
    );
}

fn open_sidebar_motion_fixture(app: &mut TestApp) -> WinId {
    app.set_terminal_size(120, 25);
    app.run_lua_result(r#"
        local patches = {}
        for i = 1, 80 do
            local path = string.format('src/file%03d.rs', i)
            patches[i] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+content %d\n', path, path, i)
        end
        smelt.git.diff = function() return {diff = smelt.diff.parse(table.concat(patches))} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(app);
    let sidebar = sidebar(app);
    focus_pane(app, sidebar);
    paint_diff(app);
    sidebar
}

#[test]
fn diff_next_file_uses_the_sidebar_cursor_before_the_next_frame() {
    let mut app = TestApp::builder().build();
    let files = open_sidebar_motion_fixture(&mut app);
    // Mix normal cursor motion and file jumps in one key batch, including
    // past the viewport edge.
    for index in (3..=31).step_by(2) {
        app.feed_batch([
            key_press(KeyCode::Char('j'), KeyModifiers::NONE),
            key_press(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ]);
        paint_diff(&mut app);
        assert_eq!(
            app.ui_probe().win(files).unwrap().cursor_abs_row(),
            index + 1
        );
        let win = app.ui_probe().win(preview(&app)).unwrap();
        let row = win.cursor_abs_row();
        let header = &win
            .row_source()
            .unwrap()
            .rows(row..row + 1, app.ui_probe().theme())[0];
        assert!(
            header.text.contains(&format!("file{index:03}.rs")),
            "{header:?}"
        );
    }
    assert!(app.ui_probe().win(files).unwrap().scroll_top() > 0);

    // A file jump followed by a normal motion in one batch returns to the
    // last painted sidebar row. The preview must return there too, without
    // another key.
    let win = preview(&app);
    let original = app.ui_probe().win(win).unwrap().cursor_abs_row();
    app.feed_batch([
        key_press(KeyCode::Char('k'), KeyModifiers::CONTROL),
        key_press(KeyCode::Char('j'), KeyModifiers::NONE),
    ]);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 32);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), original);
}

#[test]
fn diff_sidebar_motion_shift_g_reaches_bottom_and_returns_after_wheel_scroll() {
    let mut app = TestApp::builder().build();
    let sidebar = open_sidebar_motion_fixture(&mut app);
    let window = app.ui_probe().win(sidebar).unwrap();
    let total = window.row_source().unwrap().snapshot().total_rows;
    let height = u64::from(window.viewport.unwrap().rect.height);
    app.press_mod(KeyCode::Char('G'), KeyModifiers::SHIFT);
    paint_diff(&mut app);
    let window = app.ui_probe().win(sidebar).unwrap();
    assert_eq!(window.cursor_abs_row(), total - 1);
    let bottom = window.scroll_top();
    assert_eq!(bottom, total - height);
    for _ in 0..3 {
        wheel_diff(&mut app, sidebar, false);
    }
    assert!(app.ui_probe().win(sidebar).unwrap().scroll_top() < bottom);
    app.type_char('G');
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().scroll_top(), bottom);
}

#[test]
fn diff_sidebar_motion_counts_apply_to_j_and_k() {
    let mut app = TestApp::builder().build();
    let sidebar = open_sidebar_motion_fixture(&mut app);
    let start = app.ui_probe().win(sidebar).unwrap().cursor_abs_row();
    for (keys, expected) in [
        ("12j", start + 12),
        ("10k", start + 2),
        ("j", start + 3),
        ("03j", start + 6),
        ("999999999999999999999999k", 0),
    ] {
        app.type_text(keys);
        paint_diff(&mut app);
        assert_eq!(
            app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
            expected,
            "{keys}"
        );
        assert_eq!(app.ui_probe().focus(), Some(sidebar));
    }
    let total = app
        .ui_probe()
        .win(sidebar)
        .unwrap()
        .row_source()
        .unwrap()
        .snapshot()
        .total_rows;
    app.type_text("G2k");
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        total - 3
    );
    app.type_text("2j");
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        total - 1
    );
    app.type_text("gg12");
    switch_pane(&mut app);
    switch_pane(&mut app);
    let row = app.ui_probe().win(sidebar).unwrap().cursor_abs_row();
    app.type_char('j');
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        row + 1
    );
}

#[test]
fn diff_sidebar_wheel_carries_selection_and_preview_along() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 25);
    app.run_lua_result(r#"
        local patches = {}
        for i = 1, 80 do
            local path = string.format('file%03d.rs', i)
            patches[i] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+content %d\n', path, path, i)
        end
        smelt.git.diff = function() return {diff = smelt.diff.parse(table.concat(patches))} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    focus_pane(&mut app, sidebar);
    let selected = app.ui_probe().win(sidebar).unwrap().cursor_abs_row();
    for _ in 0..8 {
        wheel_diff(&mut app, sidebar, true);
    }
    let window = app.ui_probe().win(sidebar).unwrap();
    let rect = window.viewport.unwrap().rect;
    let cursor = window.cursor_abs_row();
    let top = window.scroll_top();
    assert!(top > selected);
    assert!(
        (top..top + u64::from(rect.height)).contains(&cursor),
        "the selection rides along with the viewport"
    );
    let shown = format!("content {cursor}");
    let frame = app.render_to_frame();
    assert!(frame.text().contains(&shown), "{}", frame.text());
    let selected_bg = app.ui_probe().theme().clone().get("CursorLine").bg;
    assert!(selected_bg.is_some());
    let screen_row = rect.y + (cursor - top) as u16;
    for row in rect.y..rect.y + rect.height {
        let bg = frame.styles[row as usize][rect.x as usize + 3].bg;
        assert_eq!(
            bg == selected_bg,
            row == screen_row,
            "only the selected file is highlighted: {}",
            frame.text()
        );
    }
    app.type_char('j');
    paint_diff(&mut app);
    let next = format!("content {}", cursor + 1);
    assert!(app.render_to_frame().text().contains(&next));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_groups_show_distinct_partial_patches_totals_and_file_dividers() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    for path in ["a.rs", "b.rs"] {
        std::fs::write(dir.path().join(path), "base\n").unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(dir.path().join("a.rs"), "staged\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "other staged\n").unwrap();
    git(&["add", "."]);
    std::fs::write(dir.path().join("a.rs"), "working\nextra\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), "new\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(140, 45);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    let deadline = smelt_test_support::wait::deadline();
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        if app.render_to_frame().text().contains("working") {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let frame = app.render_to_frame();
    for (section, counts) in [("unstaged 2", "+3 -1"), ("staged 2", "+2 -2")] {
        assert!(
            frame
                .rows
                .iter()
                .any(|row| row.contains(section) && row.contains(counts)),
            "{}",
            frame.text()
        );
    }
    let source = app
        .ui_probe()
        .win(preview(&app))
        .unwrap()
        .row_source()
        .unwrap();
    let text = source
        .rows(0..100, app.ui_probe().theme())
        .into_iter()
        .map(|row| row.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(text.matches("a.rs").count(), 2, "{text}");
    for line in ["- staged", "+ working", "- base", "+ staged"] {
        assert!(text.contains(line), "{text}");
    }
    for header in text
        .lines()
        .filter(|line| line.contains("  unstaged") || line.contains("  staged"))
    {
        assert!(!header.contains("+0") && !header.contains("-0"), "{header}");
    }
    for width in [140, 110] {
        app.set_terminal_size(width, 45);
        app.type_char('L');
        let frame = app.render_to_frame();
        let rect = app
            .ui_probe()
            .win(preview(&app))
            .unwrap()
            .viewport
            .unwrap()
            .rect;
        let dividers: Vec<_> = (rect.y..rect.y + rect.height)
            .filter(|row| {
                frame.rows[*row as usize]
                    .chars()
                    .skip(rect.x as usize)
                    .take(rect.width as usize)
                    .all(|ch| ch == '─')
            })
            .collect();
        assert_eq!(dividers.len(), 3, "{}", frame.text());
        for row in dividers {
            assert!(frame.rows[row as usize - 1]
                .chars()
                .skip(rect.x as usize)
                .take(rect.width as usize)
                .all(|ch| ch == ' '));
            assert!(frame.styles[row as usize][rect.x as usize].dim);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_snapshot_updates_only_on_explicit_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.name", "test"],
        vec!["config", "user.email", "test@example.invalid"],
    ] {
        assert!(git(&args).status.success());
    }
    std::fs::write(dir.path().join("a.rs"), "base\n").unwrap();
    assert!(git(&["add", "."]).status.success());
    assert!(git(&["commit", "-qm", "base"]).status.success());
    std::fs::write(dir.path().join("a.rs"), "first edit\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    let watcher_count = |app: &TestApp| app.tui.lua.core_shared().watchers.lock().unwrap().len();
    let watchers_before = watcher_count(&app);
    app.set_terminal_size(120, 35);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("first edit")
    })
    .await;

    std::fs::write(dir.path().join("a.rs"), "second edit\n").unwrap();
    let source = Arc::clone(
        app.ui_probe()
            .win(preview(&app))
            .unwrap()
            .row_source()
            .unwrap(),
    );
    app.drive_lua_tasks();
    app.tick_signals();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("first edit") && !frame.contains("second edit"),
        "{frame}"
    );
    assert!(Arc::ptr_eq(
        &source,
        app.ui_probe()
            .win(preview(&app))
            .unwrap()
            .row_source()
            .unwrap()
    ));
    assert_eq!(watcher_count(&app), watchers_before);
    app.type_char('r');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("second edit")
    })
    .await;
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/new.rs"), "created later\n").unwrap();
    app.type_char('r');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("new.rs")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(
        !frame.contains("refreshing") && !frame.contains("stale"),
        "{frame}"
    );

    assert!(git(&["add", "a.rs"]).status.success());
    app.type_char('r');
    wait_for_diff_section(&mut app, "staged 1").await;
    assert!(git(&["commit", "-qm", "external change"]).status.success());
    app.type_char('r');
    wait_for_diff_section(&mut app, "staged none").await;
    assert!(!app.render_to_frame().text().contains("a.rs"));

    // Whole-file staging uses current contents of snapshot paths, not old patch bytes.
    std::fs::write(dir.path().join("src/new.rs"), "latest contents\n").unwrap();
    std::fs::write(dir.path().join("src/extra.rs"), "not in snapshot\n").unwrap();
    app.type_char('s');
    wait_for_diff_section(&mut app, "staged 1").await;
    assert_eq!(git(&["show", ":src/new.rs"]).stdout, b"latest contents\n");
    assert!(git(&["ls-files", "src/extra.rs"]).stdout.is_empty());
    assert!(app.render_to_frame().text().contains("extra.rs"));
    app.press(KeyCode::Esc);
    assert_eq!(watcher_count(&app), watchers_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_merge_conflict_remains_visible_with_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.name", "test"],
        vec!["config", "user.email", "test@example.invalid"],
    ] {
        assert!(git(&args).status.success());
    }
    let path = dir.path().join("conflict.rs");
    std::fs::write(&path, "base\n").unwrap();
    assert!(git(&["add", "."]).status.success());
    assert!(git(&["commit", "-qm", "base"]).status.success());
    assert!(git(&["branch", "other"]).status.success());
    std::fs::write(&path, "ours\n").unwrap();
    assert!(git(&["commit", "-qam", "ours"]).status.success());
    assert!(git(&["checkout", "-q", "other"]).status.success());
    std::fs::write(&path, "theirs\n").unwrap();
    assert!(git(&["commit", "-qam", "theirs"]).status.success());
    assert!(!git(&["merge", "-"]).status.success());
    std::fs::write(dir.path().join("z-new"), "untracked\n").unwrap();
    let before = std::fs::read(dir.path().join(".git/index")).unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 35);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("z-new")
    })
    .await;
    let text = app.render_to_frame().text();
    assert!(
        text.contains("U conflict.rs") && text.contains("<<<<<<<"),
        "{text}"
    );
    assert!(
        text.contains("unstaged 2") && text.contains("staged none"),
        "{text}"
    );
    assert_eq!(
        std::fs::read(dir.path().join(".git/index")).unwrap(),
        before
    );
    app.type_char('q');
    std::fs::write(&path, "theirs\n").unwrap();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    let deadline = smelt_test_support::wait::deadline();
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        if app
            .render_to_frame()
            .text()
            .contains("resolve conflicts, then stage")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{}",
            app.render_to_frame().text()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        std::fs::read(dir.path().join(".git/index")).unwrap(),
        before
    );
    app.type_char('s');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("unstaged 1")
    })
    .await;
    assert!(git(&["ls-files", "--unmerged"]).stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
}

#[test]
fn diff_sidebar_has_neutral_names_colored_status_and_green_red_counts() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(r#"
        local patch = 'diff --git a/src/modified.rs b/src/modified.rs\n@@ -1 +1,2 @@\n-old\n+new\n+extra\n'
          .. 'diff --git a/src/added.rs b/src/added.rs\nnew file mode 100644\n@@ -0,0 +1 @@\n+added\n'
          .. 'diff --git a/src/deleted.rs b/src/deleted.rs\ndeleted file mode 100644\n@@ -1 +0,0 @@\n-deleted\n'
        smelt.git.diff = function() return {diff = smelt.diff.parse(patch)} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    let lines = app
        .ui_probe()
        .buf(app.ui_probe().win(sidebar).unwrap().buf)
        .unwrap()
        .lines()
        .to_vec();
    assert!(!lines.join("\n").contains('['));
    assert!(lines[0].contains("unstaged 3"));
    assert_eq!(lines[1].trim_end(), "▼ src/");
    assert!(!lines
        .iter()
        .any(|line| line.contains("+0") || line.contains("-0")));
    let frame = app.render_to_frame();
    for (name, added, deleted, group) in [
        ("added.rs", "+1", "", "SmeltSuccess"),
        ("deleted.rs", "", "-1", "ErrorMsg"),
        ("modified.rs", "+2", "-1", "WarningMsg"),
    ] {
        let index = lines.iter().position(|line| line.contains(name)).unwrap();
        let line = &lines[index];
        assert!(line.contains(added) && line.contains(deleted), "{line}");
        let window = app.ui_probe().win(sidebar).unwrap();
        let row = usize::from(window.viewport.unwrap().rect.y) + index;
        let name_col =
            smelt_buffer::text::byte_to_cell(&frame.rows[row], frame.rows[row].find(name).unwrap());
        let left = name_col - smelt_buffer::text::byte_to_cell(line, line.find(name).unwrap());
        let theme = app.ui_probe().theme().clone();
        assert_eq!(
            frame.styles[row][name_col].fg,
            theme.resolve(smelt_core::theme::intern("Normal")).fg
        );
        let status_col = left + line.find(|c: char| !c.is_whitespace()).unwrap();
        assert_eq!(
            frame.styles[row][status_col].fg,
            theme.resolve(smelt_core::theme::intern(group)).fg
        );
        for (text, group) in [
            (added, "SmeltDiffAddCount"),
            (deleted, "SmeltDiffDeleteCount"),
        ] {
            if text.is_empty() {
                continue;
            }
            let col = left + smelt_buffer::text::byte_to_cell(line, line.find(text).unwrap());
            assert_eq!(
                frame.styles[row][col].fg,
                theme.get(group).fg,
                "{name}, {text} at {col}: {}",
                frame.rows[row]
            );
        }
    }
}

#[test]
fn diff_sidebar_keeps_tree_layout_and_ctrl_w_switches_panes() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(r#"
        local patch = 'diff --git a/crates/core/src/diff/filename.rs b/crates/core/src/diff/filename.rs\n@@ -0,0 +1 @@\n+content\n'
          .. 'diff --git a/README b/README\n@@ -0,0 +1 @@\n+readme\n'
        smelt.git.diff = function() return {diff = smelt.diff.parse(patch)} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    let source = Arc::clone(app.ui_probe().win(sidebar).unwrap().row_source().unwrap());
    let rows = source.rows(0..100, app.ui_probe().theme());
    let snapshot = source.snapshot();
    let win = preview(&app);
    for key in ['w', 'h', 'l'] {
        for focus in [win, sidebar] {
            if key == 'w' {
                switch_pane(&mut app);
            } else {
                app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
                app.type_char(if focus == sidebar { 'h' } else { 'l' });
            }
            paint_diff(&mut app);
            assert_eq!(app.ui_probe().focus(), Some(focus));
            assert_eq!(source.snapshot(), snapshot);
            assert!(app
                .render_to_frame()
                .text()
                .contains(" status  branch  history "));
        }
    }
    let staged = rows
        .iter()
        .position(|row| row.text.starts_with("staged none"))
        .unwrap();
    assert!(rows[0].text.starts_with("unstaged 2"));
    assert!(rows[1].text.starts_with("▼ crates/"));
    assert!(rows[staged - 1].text.trim().is_empty());
    assert_eq!(
        rows.len(),
        staged + 1,
        "empty sections have no placeholder row"
    );
    for row in [0, staged] {
        click_diff_row(&mut app, sidebar, row as u16);
        app.type_text(" hl");
        app.press(KeyCode::Enter);
        paint_diff(&mut app);
        assert_eq!(app.ui_probe().focus(), Some(sidebar));
        assert_eq!(source.snapshot(), snapshot);
    }
    app.type_char('k');
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        staged as u64 - 2
    );
    app.type_char('j');
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
        staged as u64
    );

    let file = rows
        .iter()
        .position(|row| row.text.contains("filename.rs"))
        .unwrap();
    let frame = app.render_to_frame();
    let rect = app.ui_probe().win(sidebar).unwrap().viewport.unwrap().rect;
    let row = usize::from(rect.y) + file;
    let col = smelt_buffer::text::byte_to_cell(
        &frame.rows[row],
        frame.rows[row].find("filename.rs").unwrap(),
    );
    let theme = app.ui_probe().theme().clone();
    assert_eq!(frame.styles[row][col].fg, theme.get("Normal").fg);
    assert_eq!(
        frame.styles[usize::from(rect.y) + 1][usize::from(rect.x) + 3].fg,
        theme.get("Comment").fg
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_fugitive_keys_move_entries_advance_in_section_and_preserve_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    // Wider than the preview, so the patch can pan.
    const NEW: &str =
        "new file whose only line is wider than the preview pane of this terminal size\n";
    git(&["init", "-q"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(dir.path().join("a.rs"), "base\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(dir.path().join("a.rs"), "staged\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "other staged\n").unwrap();
    git(&["add", "."]);
    std::fs::write(dir.path().join("a.rs"), "working\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), NEW).unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 2").await;
    let win = preview(&app);
    let sidebar = sidebar(&app);
    let source = Arc::clone(app.ui_probe().win(win).unwrap().row_source().unwrap());
    let selected_header = |app: &TestApp| {
        let window = app.ui_probe().win(win).unwrap();
        let row = window.cursor_abs_row();
        window
            .row_source()
            .unwrap()
            .rows(row..row + 1, app.ui_probe().theme())[0]
            .text
            .clone()
    };
    focus_pane(&mut app, win);
    app.type_text("4GL");
    paint_diff(&mut app);
    let left = app.ui_probe().win(win).unwrap().scroll_left;
    assert!(left > 0);
    app.type_char('-');
    wait_for_diff_section(&mut app, "unstaged 1").await;
    assert_eq!(git(&["show", ":a.rs"]), "working\n");
    assert_eq!(git(&["show", ":b.rs"]), "other staged\n");
    assert!(selected_header(&app).contains("c.rs"));
    assert!(selected_header(&app).contains("unstaged"));
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_left, left);
    assert_eq!(app.ui_probe().focus(), Some(win));
    assert!(!Arc::ptr_eq(
        &source,
        app.ui_probe().win(win).unwrap().row_source().unwrap()
    ));
    assert!(
        source
            .rows(0..100, app.ui_probe().theme())
            .iter()
            .any(|row| row.text == "- staged"),
        "old snapshots remain immutable"
    );

    switch_pane(&mut app);
    app.type_char('s');
    wait_for_diff_section(&mut app, "unstaged none").await;
    assert_eq!(git(&["show", ":c.rs"]), NEW);
    assert!(app
        .render_to_frame()
        .text()
        .contains("everything is staged"));
    assert!(app.ui_probe().win(win).unwrap().row_source().is_none());
    let index = git(&["diff", "--cached"]);
    app.type_text("--s");
    app.drive_lua_tasks();
    paint_diff(&mut app);
    assert_eq!(
        git(&["diff", "--cached"]),
        index,
        "empty section must not toggle a staged entry"
    );
    assert!(app.ui_probe().win(win).unwrap().row_source().is_none());

    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().focus(), Some(sidebar));
    assert!(selected_header(&app).contains("a.rs"));
    app.type_char('u');
    wait_for_diff_section(&mut app, "staged 2").await;
    assert_eq!(git(&["show", ":a.rs"]), "base\n");
    assert!(selected_header(&app).contains("b.rs"));
    app.type_char('-');
    wait_for_diff_section(&mut app, "staged 1").await;
    assert_eq!(git(&["show", ":b.rs"]), "base\n");
    assert!(selected_header(&app).contains("c.rs"));
    app.type_char('-');
    wait_for_diff_section(&mut app, "staged none").await;
    assert!(git(&["diff", "--cached", "--name-only"]).is_empty());
    assert!(app.render_to_frame().text().contains("nothing staged"));
    app.type_char('-');
    app.drive_lua_tasks();
    assert!(git(&["diff", "--cached", "--name-only"]).is_empty());

    app.press_mod(KeyCode::Char('k'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert!(selected_header(&app).contains("c.rs"));
    app.type_char('u');
    app.drive_lua_tasks();
    assert!(
        git(&["diff", "--cached", "--name-only"]).is_empty(),
        "u on unstaged is inert"
    );
    app.type_char('s');
    wait_for_diff_section(&mut app, "unstaged 2").await;
    assert!(
        selected_header(&app).contains("b.rs"),
        "last entry falls back to previous file"
    );
    assert_eq!(git(&["diff", "--cached", "--name-only"]), "c.rs\n");
    for (path, body) in [
        ("a.rs", "working\n"),
        ("b.rs", "other staged\n"),
        ("c.rs", NEW),
    ] {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            body
        );
    }
    app.press(KeyCode::Esc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_refresh_preserves_folder_and_section_stage_targets() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    std::fs::create_dir_all(dir.path().join("b/nested")).unwrap();
    for path in ["b/one.rs", "b/nested/two.rs", "z.rs"] {
        std::fs::write(dir.path().join(path), "new\n").unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 35);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 3").await;
    let sidebar = sidebar(&app);
    focus_pane(&mut app, sidebar);
    app.type_text("ggjh");
    paint_diff(&mut app);
    let selected_label = |app: &TestApp| {
        let win = app.ui_probe().win(sidebar).unwrap();
        let row = win.cursor_abs_row();
        win.row_source()
            .unwrap()
            .rows(row..row + 1, app.ui_probe().theme())[0]
            .text
            .trim()
            .to_string()
    };
    assert_eq!(selected_label(&app), "▶ b/");

    std::fs::create_dir(dir.path().join("a")).unwrap();
    std::fs::write(dir.path().join("a/new.rs"), "new\n").unwrap();
    app.type_char('r');
    wait_for_diff_section(&mut app, "unstaged 4").await;
    assert_eq!(
        selected_label(&app),
        "▶ b/",
        "refresh changed the staging target"
    );
    app.type_char('-');
    wait_for_diff_section(&mut app, "staged 2").await;
    assert_eq!(git(&["ls-files"]), "b/nested/two.rs\nb/one.rs\n");

    let source = app.ui_probe().win(sidebar).unwrap().row_source().unwrap();
    let staged_row = source
        .rows(0..source.snapshot().total_rows, app.ui_probe().theme())
        .iter()
        .position(|row| row.text.starts_with("staged "))
        .unwrap();
    click_diff_row(&mut app, sidebar, staged_row as u16);
    assert!(selected_label(&app).starts_with("staged 2"));
    std::fs::write(dir.path().join("a/extra.rs"), "new\n").unwrap();
    app.type_char('r');
    wait_for_diff_section(&mut app, "unstaged 3").await;
    assert!(
        selected_label(&app).starts_with("staged 2"),
        "{}",
        selected_label(&app)
    );
    app.type_char('u');
    wait_for_diff_section(&mut app, "staged none").await;
    assert!(git(&["ls-files"]).is_empty());
    app.press(KeyCode::Esc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_tree_groups_toggle_index_entries() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
    for path in ["src/a.rs", "src/nested/b.rs", "outside.rs"] {
        std::fs::write(dir.path().join(path), "base\n").unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(dir.path().join("src/a.rs"), "partial\n").unwrap();
    git(&["add", "src/a.rs"]);
    for path in ["src/a.rs", "src/nested/b.rs", "outside.rs"] {
        std::fs::write(dir.path().join(path), "working\n").unwrap();
    }
    std::fs::write(dir.path().join("src/new.rs"), "new\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 4").await;
    let sidebar = sidebar(&app);
    focus_pane(&mut app, sidebar);
    // Select and collapse src, then stage all descendants, not outside.rs.
    app.type_text("ggjh-");
    wait_for_diff_section(&mut app, "unstaged 1").await;
    assert_eq!(
        git(&["diff", "--cached", "--name-only"]),
        "src/a.rs\nsrc/nested/b.rs\nsrc/new.rs\n"
    );
    assert_eq!(git(&["show", ":src/a.rs"]), "working\n");

    // Stage the entire unstaged section, then unstage the staged section.
    app.type_text("gg-");
    wait_for_diff_section(&mut app, "unstaged none").await;
    assert_eq!(git(&["diff", "--cached", "--name-only"]).lines().count(), 4);
    // One row down: the cursor steps over the blank row between sections.
    app.type_text("ggj-");
    wait_for_diff_section(&mut app, "staged none").await;
    assert!(git(&["diff", "--cached"]).is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/a.rs")).unwrap(),
        "working\n"
    );

    // Explicit stage/unstage also work on section and folder selections.
    app.type_text("ggs");
    wait_for_diff_section(&mut app, "unstaged none").await;
    app.type_text("ggjju");
    wait_for_diff_section(&mut app, "staged 1").await;
    assert_eq!(git(&["diff", "--cached", "--name-only"]), "outside.rs\n");
    app.press(KeyCode::Esc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_tree_staging_keeps_sidebar_scroll() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::create_dir(dir.path().join("src")).unwrap();
    for index in 0..160 {
        if index == 80 {
            git(&["add", "."]);
        }
        std::fs::write(dir.path().join(format!("src/file{index:03}.rs")), "new\n").unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(110, 24);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("unstaged 80")
    })
    .await;
    let sidebar = sidebar(&app);
    let rect = app.ui_probe().win(sidebar).unwrap().viewport.unwrap().rect;
    // Land inside each section, independent of the wheel's acceleration.
    app.fixed_wheel(3);
    for (key, counts, wheels) in [('s', [79, 78, 77], 8), ('u', [78, 79, 80], 24)] {
        for _ in 0..wheels {
            wheel_diff(&mut app, sidebar, true);
        }
        click_diff_row(&mut app, sidebar, 6);
        for (pass, remaining) in counts.into_iter().enumerate() {
            let window = app.ui_probe().win(sidebar).unwrap();
            let top = window.scroll_top();
            let cursor = window.cursor_abs_row();
            assert!(top > 0);
            assert_eq!(cursor - top, 6);
            let source = window.row_source().unwrap();
            let first = source.rows(top..top + 1, app.ui_probe().theme())[0]
                .text
                .clone();
            let next = source.rows(cursor + 1..cursor + 2, app.ui_probe().theme())[0]
                .text
                .clone();
            if pass > 0 {
                switch_pane(&mut app);
            }
            app.type_char(key);
            let deadline = smelt_test_support::wait::deadline();
            loop {
                app.feed_one(SourceEvent::LuaWakeup);
                paint_diff(&mut app);
                let window = app.ui_probe().win(sidebar).unwrap();
                let source = window.row_source().unwrap();
                let refreshed = source.rows(0..1, app.ui_probe().theme())[0]
                    .text
                    .contains(&format!("unstaged {remaining}"));
                // Unstaging inserts a row above the staged section.
                let shift = u64::from(key == 'u' && refreshed);
                assert_eq!(window.viewport.unwrap().rect, rect);
                assert_eq!(
                    window.scroll_top(),
                    top + shift,
                    "{key}: sidebar viewport moved"
                );
                // From the file list the key moves the cursor to the next
                // file at once; the refreshed tree then puts that file on
                // the staged file's row. Every other pass stages the hunk
                // under the patch cursor, which leaves the file list alone.
                let advanced = pass % 2 == 0 && !refreshed;
                assert_eq!(
                    window.cursor_abs_row(),
                    cursor + shift + u64::from(advanced),
                    "the next file should occupy the same screen row"
                );
                assert_eq!(
                    source.rows(top + shift..top + shift + 1, app.ui_probe().theme())[0].text,
                    first
                );
                if refreshed {
                    assert_eq!(
                        source.rows(cursor + shift..cursor + shift + 1, app.ui_probe().theme())[0]
                            .text,
                        next
                    );
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{}",
                    app.render_to_frame().text()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
    app.press(KeyCode::Esc);
}

fn open_folder_click_fixture(app: &mut TestApp) -> WinId {
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        local patch = 'diff --git a/src/nested/a.rs b/src/nested/a.rs\n@@ -0,0 +1,100 @@\n'
            .. string.rep('+abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789\n', 100)
            .. 'diff --git a/src/z.rs b/src/z.rs\n@@ -0,0 +1 @@\n+other source\n'
            .. 'diff --git a/tests/test.rs b/tests/test.rs\n@@ -0,0 +1 @@\n+test\n'
        smelt.git.diff = function() return { diff = smelt.diff.parse(patch) } end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(app);
    let preview = preview(app);
    focus_pane(app, preview);
    app.type_text("70GL");
    paint_diff(app);
    sidebar(app)
}

#[test]
fn diff_tree_passive_preview_sync_keeps_folders_collapsed() {
    let mut app = TestApp::builder().build();
    let sidebar = open_folder_click_fixture(&mut app);
    let source = Arc::clone(app.ui_probe().win(sidebar).unwrap().row_source().unwrap());
    click_diff_row(&mut app, sidebar, 1);
    let collapsed = source.snapshot().total_rows;
    switch_pane(&mut app);
    paint_diff(&mut app);
    assert_eq!(source.snapshot().total_rows, collapsed);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 1);
    app.type_text("jk");
    for down in [true, false] {
        let win = preview(&app);
        wheel_diff(&mut app, win, down);
        assert_eq!(source.snapshot().total_rows, collapsed);
        assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 1);
    }
    app.type_char('r');
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let refreshed = app.ui_probe().win(sidebar).unwrap().row_source().unwrap();
    assert!(!Arc::ptr_eq(&source, refreshed));
    assert_eq!(refreshed.snapshot().total_rows, collapsed);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 1);

    // Reading into the folded subtree highlights the visible folder, not the
    // previous file. Following the preview must not expand that folder.
    for (motion, path) in [("G", "test.rs"), ("gg", "src/")] {
        app.type_text(motion);
        paint_diff(&mut app);
        let tree = app.ui_probe().win(sidebar).unwrap();
        let row = tree.cursor_abs_row();
        let source = tree.row_source().unwrap();
        let line = &source.rows(row..row + 1, app.ui_probe().theme())[0].text;
        assert!(line.contains(path), "{motion} selected {line:?}");
        assert_eq!(source.snapshot().total_rows, collapsed);
    }
}

#[test]
fn diff_tree_folder_click_selects_on_press_and_toggles_on_release() {
    let mut app = TestApp::builder().build();
    let sidebar = open_folder_click_fixture(&mut app);
    let win = preview(&app);
    let position = |app: &TestApp| {
        let window = app.ui_probe().win(win).unwrap();
        (
            window.cursor_abs_row(),
            window.scroll_top(),
            window.scroll_left,
        )
    };
    let before = position(&app);
    assert_eq!(before.0, 69);
    assert!(before.1 > 0);
    assert_eq!(before.2, 4);
    let source = Arc::clone(app.ui_probe().win(sidebar).unwrap().row_source().unwrap());
    let total = source.snapshot().total_rows;
    let rect = app.ui_probe().win(sidebar).unwrap().viewport.unwrap().rect;
    for (row, hidden) in [(1, 3), (2, 1), (5, 1)] {
        for (kind, expanded) in [
            (MouseEventKind::Down(MouseButton::Left), true),
            (MouseEventKind::Up(MouseButton::Left), false),
            (MouseEventKind::Down(MouseButton::Left), false),
            (MouseEventKind::Up(MouseButton::Left), true),
        ] {
            let generation =
                source.snapshot().generation + u64::from(matches!(kind, MouseEventKind::Up(_)));
            app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                kind,
                row: rect.y + row,
                column: rect.x + 3,
                modifiers: KeyModifiers::NONE,
            })));
            for _ in 0..3 {
                paint_diff(&mut app);
                let frame = app.render_to_frame();
                assert_eq!(app.ui_probe().focus(), Some(sidebar));
                assert_eq!(
                    app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
                    u64::from(row)
                );
                assert_eq!(position(&app), before, "{kind:?}: {}", frame.text());
                assert_eq!(source.snapshot().generation, generation, "{kind:?}");
                assert_eq!(
                    source.snapshot().total_rows,
                    if expanded { total } else { total - hidden },
                    "{kind:?}: {}",
                    frame.text()
                );
                assert_eq!(
                    frame.styles[usize::from(rect.y + row)][usize::from(rect.x + rect.width - 4)]
                        .bg,
                    app.ui_probe().theme().clone().get("CursorLine").bg,
                    "the pressed folder must stay highlighted: {}",
                    frame.text()
                );
            }
        }
    }
    click_diff_row(&mut app, sidebar, 1);
    switch_pane(&mut app);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().focus(), Some(win));
    assert_eq!(position(&app), before);
    assert_eq!(source.snapshot().total_rows, total - 3);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 1);
    app.type_text("jk");
    paint_diff(&mut app);
    assert_eq!(source.snapshot().total_rows, total - 3);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 1);
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert_eq!(source.snapshot().total_rows, total);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 4);
}

#[test]
fn diff_tree_consecutive_folder_clicks_work_after_projection_changes() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        local patches = {}
        for _, dir in ipairs({'a', 'b', 'c'}) do
            for i = 1, 30 do
                local path = string.format('%s/file%02d.rs', dir, i)
                patches[#patches + 1] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+content\n', path, path)
            end
        end
        smelt.git.diff = function() return {diff = smelt.diff.parse(table.concat(patches))} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    let source = Arc::clone(app.ui_probe().win(sidebar).unwrap().row_source().unwrap());
    let preview = preview(&app);
    let preview_position = |app: &TestApp| {
        let window = app.ui_probe().win(preview).unwrap();
        (
            window.cursor_abs_row(),
            window.scroll_top(),
            window.scroll_left,
        )
    };
    let position = preview_position(&app);
    for (folder, expanded) in [
        ("a", false),
        ("b", false),
        ("c", false),
        ("c", true),
        ("b", true),
        ("a", true),
    ] {
        let row = source
            .rows(0..100, app.ui_probe().theme())
            .iter()
            .position(|row| row.text.contains(&format!("{folder}/")))
            .unwrap();
        let rect = app.ui_probe().win(sidebar).unwrap().viewport.unwrap().rect;
        let top = app.ui_probe().win(sidebar).unwrap().scroll_top();
        let screen_row = row as u64 - top;
        assert!(screen_row < u64::from(rect.height));
        let generation = source.snapshot().generation;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            // The terminal loop publishes native focus changes before flushing Lua callbacks.
            app.tui.dispatch_terminal_event(Event::Mouse(MouseEvent {
                kind,
                row: rect.y + screen_row as u16,
                column: rect.x + 1,
                modifiers: KeyModifiers::NONE,
            }));
            app.dispatch_ui_window_events(false);
            app.render_silent();
            app.feed_one(SourceEvent::Tick(100));
            app.dispatch_ui_window_events(true);
            app.render_silent();
            assert_eq!(app.ui_probe().focus(), Some(sidebar));
            assert_eq!(
                app.ui_probe().win(sidebar).unwrap().cursor_abs_row(),
                row as u64
            );
            assert_eq!(preview_position(&app), position);
        }
        assert_eq!(
            source.snapshot().generation,
            generation + 1,
            "{folder}, expanded={expanded}: {}",
            app.render_to_frame().text()
        );
        let prefix = if expanded { "▼" } else { "▶" };
        assert!(
            source.rows(row as u64..row as u64 + 1, app.ui_probe().theme())[0]
                .text
                .starts_with(&format!("{prefix} {folder}/"))
        );
    }
}

#[test]
fn diff_tree_folder_click_cancels_when_its_target_changes() {
    for interruption in [
        "other row",
        "outside",
        "refresh",
        "resize",
        "focus",
        "keyboard",
    ] {
        let mut app = TestApp::builder().build();
        let sidebar = open_folder_click_fixture(&mut app);
        let win = preview(&app);
        let position = |app: &TestApp| {
            let window = app.ui_probe().win(win).unwrap();
            (
                window.cursor_abs_row(),
                window.scroll_top(),
                window.scroll_left,
            )
        };
        let before = position(&app);
        let rect = app.ui_probe().win(sidebar).unwrap().viewport.unwrap().rect;
        let mut event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: rect.y + 1,
            column: rect.x + 3,
            modifiers: KeyModifiers::NONE,
        };
        app.feed_one(SourceEvent::Term(Event::Mouse(event)));
        paint_diff(&mut app);
        match interruption {
            "other row" => event.row += 2,
            "outside" => event.column += rect.width,
            "refresh" => {
                app.type_char('r');
                app.drive_lua_tasks();
            }
            "resize" => app.set_terminal_size(120, 30),
            "focus" => switch_pane(&mut app),
            "keyboard" => app.type_char('h'),
            _ => unreachable!(),
        }
        paint_diff(&mut app);
        let source = Arc::clone(app.ui_probe().win(sidebar).unwrap().row_source().unwrap());
        let snapshot = source.snapshot();
        event.kind = MouseEventKind::Drag(MouseButton::Left);
        app.feed_one(SourceEvent::Term(Event::Mouse(event)));
        paint_diff(&mut app);
        event.kind = MouseEventKind::Up(MouseButton::Left);
        app.feed_one(SourceEvent::Term(Event::Mouse(event)));
        paint_diff(&mut app);
        assert_eq!(source.snapshot(), snapshot, "{interruption}");
        // Resizing may clamp the preview viewport to its larger height, and a
        // drag to another row selects through to the file there.
        if !matches!(interruption, "resize" | "other row") {
            assert_eq!(position(&app), before, "{interruption}");
        }
        let cursor = app.ui_probe().win(sidebar).unwrap().cursor_abs_row();
        match interruption {
            "other row" => assert_eq!(cursor, 3),
            "outside" => assert_eq!(cursor, 1),
            _ => {}
        }
    }
}

#[test]
fn diff_tree_mouse_folders_keyboard_navigation_and_explicit_file_reveal() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_config_lua(r#"
        local patch = 'diff --git a/src/z.rs b/src/z.rs\n@@ -0,0 +1,60 @@\n'
            .. string.rep('+let value = 42;\n', 60)
            .. 'diff --git a/src/nested/a.lua b/src/nested/a.lua\n@@ -0,0 +1,2 @@\n+local value = "hello"\n+return value\n'
            .. 'diff --git a/tests/test.py b/tests/test.py\n@@ -0,0 +1 @@\n+assert True\n'
            .. 'diff --git a/README.md b/README.md\n@@ -0,0 +1 @@\n+# Read me\n'
        smelt.git.diff = function() return { diff = smelt.diff.parse(patch) } end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    app.render_silent();
    app.dispatch_ui_window_events(false);
    let sidebar = sidebar(&app);
    let win = preview(&app);
    let tree = |app: &TestApp| {
        app.ui_probe()
            .buf(app.ui_probe().win(sidebar).unwrap().buf)
            .unwrap()
            .lines()
            .join("\n")
    };
    assert!(tree(&app).contains("\n▼ src/"), "{}", tree(&app));
    assert!(tree(&app).contains("\n  ▼ nested/"));
    assert!(!tree(&app).contains('['));
    assert!(!tree(&app).contains("src/z.rs"));
    click_diff_row(&mut app, sidebar, 3);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 0);
    click_diff_row(&mut app, sidebar, 2);
    assert!(!tree(&app).contains("a.lua"));
    assert!(tree(&app).contains("\n  ▶ nested/"));
    click_diff_row(&mut app, sidebar, 2);
    assert!(tree(&app).contains("a.lua"));
    click_diff_row(&mut app, sidebar, 2);
    click_diff_row(&mut app, sidebar, 3);
    click_diff_row(&mut app, sidebar, 1);
    assert!(!tree(&app).contains("z.rs"));
    switch_pane(&mut app);
    assert_eq!(app.ui_probe().focus(), Some(win));
    app.type_char('G');
    app.render_silent();
    app.dispatch_ui_window_events(false);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 77);
    app.type_text("7G");
    app.render_silent();
    app.dispatch_ui_window_events(false);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 6);
    assert!(
        !tree(&app).contains("z.rs"),
        "passive preview navigation reopened src"
    );
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    app.press_mod(KeyCode::Char('k'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert!(
        tree(&app).contains("z.rs"),
        "{}\n{}",
        tree(&app),
        app.render_to_frame().text()
    );
    assert!(!tree(&app).contains("a.lua"), "unrelated folder reopened");
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_row(), 3);
    switch_pane(&mut app);
    app.type_text("hh");
    app.render_silent();
    assert!(!tree(&app).contains("z.rs"));
    app.type_text("ljl");
    app.render_silent();
    assert!(tree(&app).contains("a.lua"));
    click_diff_row(&mut app, sidebar, 1);
    assert!(!tree(&app).contains("a.lua"));
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().focus(), Some(sidebar));
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 3);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 0);
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_abs_row(), 4);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 6);
}

#[test]
fn native_window_focus_observers_follow_keyboard_and_mouse_without_duplicates() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        focus_events = {}
        local function pane(name)
            local buf = smelt.buf.new()
            buf:set_lines({name})
            local win = smelt.win.new(buf, {name = name, surface = 'readonly_text'})
            win:on('focus', function() table.insert(focus_events, name .. ':focus') end)
            win:on('blur', function() table.insert(focus_events, name .. ':blur') end)
            return win
        end
        focus_left, focus_right = pane('focus.left'), pane('focus.right')
        smelt.overlay.new({width = '90%', height = '80%', modal = true,
            layout = smelt.ui.hbox({
                {smelt.ui.leaf(focus_left), width = '50%'},
                {smelt.ui.leaf(focus_right), width = 'fill'},
            })})
        focus_left:focus()
    "#,
    )
    .unwrap();
    paint_diff(&mut app);
    app.run_lua_result("focus_right:focus()").unwrap();
    paint_diff(&mut app);
    app.run_lua_result("focus_right:focus()").unwrap();
    paint_diff(&mut app);
    let left = app.ui_probe().named_win("focus.left").unwrap();
    click_diff_row(&mut app, left, 0);
    assert_eq!(
        app.eval_lua::<String>("return table.concat(focus_events, ',')")
            .unwrap(),
        "focus.left:focus,focus.left:blur,focus.right:focus,focus.right:blur,focus.left:focus"
    );
}

#[test]
fn diff_scrolled_tree_click_targets_the_visible_file() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(
        r#"
        local patches = {}
        for i = 1, 80 do
            local path = string.format('src/file%03d.rs', i)
            patches[i] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1,40 @@\n', path, path)
                .. string.rep('+let value = 42;\n', 40)
        end
        smelt.git.diff = function() return { diff = smelt.diff.parse(table.concat(patches)) } end
        smelt.cmd.run('diff')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    let row = show_tree_row(&mut app, sidebar, 73);
    assert!(app.ui_probe().win(sidebar).unwrap().scroll_top() > 0);
    click_diff_row(&mut app, sidebar, row);
    assert_eq!(
        app.ui_probe().win(preview(&app)).unwrap().cursor_abs_row(),
        71 * 44
    );
    assert!(app.render_to_frame().text().contains("src/file072.rs"));
}

#[test]
fn diff_source_rows_have_syntax_foregrounds_over_diff_backgrounds() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        smelt.git.diff = function() return { diff = smelt.diff.parse(
            'diff --git a/main.rs b/main.rs\n@@ -1 +1 @@\n-let answer = 41;\n+let answer = "界";\n') } end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    app.wait_for_document("smelt.diff.status.preview", Duration::from_secs(5));
    let window = app.ui_probe().win(preview(&app)).unwrap();
    let source = Arc::clone(window.row_source().unwrap());
    let generation = source.snapshot().generation;
    let buf = app.ui_probe().buf(window.buf).unwrap();
    let row = buf
        .lines()
        .iter()
        .position(|line| line.contains("+ let answer"))
        .unwrap();
    let spans = buf.highlights_at(row);
    assert!(spans
        .iter()
        .any(|span| span.hl == smelt_core::theme::intern("SmeltDiffAddBg")));
    let syntax: std::collections::HashSet<_> = spans
        .iter()
        .filter(|span| span.col_start >= 2)
        .map(|span| span.hl)
        .collect();
    assert!(
        syntax.len() >= 3,
        "missing keyword/string/token colors: {spans:?}"
    );
    let frame = app.render_to_frame();
    let mut token_cells = Vec::new();
    for (needle, group) in [("+ let", "SmeltDiffAddBg"), ("- let", "SmeltDiffDeleteBg")] {
        let row = frame
            .rows
            .iter()
            .position(|line| line.contains(needle))
            .unwrap();
        let byte = frame.rows[row].find(needle).unwrap() + 2;
        let col = smelt_buffer::text::byte_to_cell(&frame.rows[row], byte);
        let expected = app
            .ui_probe()
            .theme()
            .clone()
            .resolve(smelt_core::theme::intern(group))
            .bg;
        assert!(expected.is_some());
        assert_eq!(frame.styles[row][col].bg, expected, "syntax erased {group}");
        token_cells.push((row, col, group));
    }

    app.run_lua_result(
        r#"
        local spec = smelt.theme.spec('default')
        spec.syntax = 'Catppuccin Mocha'
        spec.groups.SmeltDiffAddBg = { bg = { 10, 60, 30 } }
        spec.groups.SmeltDiffDeleteBg = { bg = { 70, 30, 20 } }
        smelt.theme.apply(spec)
    "#,
    )
    .unwrap();
    let repainted = app.render_to_frame();
    assert!(Arc::ptr_eq(
        &source,
        app.ui_probe()
            .win(preview(&app))
            .unwrap()
            .row_source()
            .unwrap()
    ));
    assert_eq!(source.snapshot().generation, generation);
    for (row, col, group) in token_cells {
        assert_ne!(repainted.styles[row][col].fg, frame.styles[row][col].fg);
        assert_eq!(
            repainted.styles[row][col].bg,
            app.ui_probe()
                .theme()
                .clone()
                .resolve(smelt_core::theme::intern(group))
                .bg,
            "cached syntax did not pick up the new {group}"
        );
    }
}

#[test]
fn diff_full_width_backgrounds_markers_and_inline_changes_survive_pan_and_theme() {
    use smelt_core::style::Color;
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        smelt.git.diff = function() return {diff = smelt.diff.parse(
            'diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n-\tlet message = "hello 界 old world";\n+\tlet message = "hello 界 new world";\n')} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    app.wait_for_document("smelt.diff.status.preview", Duration::from_secs(5));
    // `L` pans the patch only where it has focus.
    let win = preview(&app);
    focus_pane(&mut app, win);
    for pass in 0..3 {
        let frame = app.render_to_frame();
        let rect = app
            .ui_probe()
            .win(preview(&app))
            .unwrap()
            .viewport
            .unwrap()
            .rect;
        let theme = app.ui_probe().theme().clone();
        for (needle, marker, color, base, inline) in [
            (
                "old world",
                "- ",
                Color::Red,
                "SmeltDiffDeleteBg",
                "SmeltDiffDeleteInlineBg",
            ),
            (
                "new world",
                "+ ",
                Color::Green,
                "SmeltDiffAddBg",
                "SmeltDiffAddInlineBg",
            ),
        ] {
            let row = frame
                .rows
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("pass {pass}: no {needle:?}:\n{}", frame.text()));
            let base = theme.resolve(smelt_core::theme::intern(base)).bg;
            let inline = theme.resolve(smelt_core::theme::intern(inline)).bg;
            let byte = frame.rows[row].find(needle).unwrap();
            // Snapshot rows already contain a cell for each wide-glyph continuation.
            let start = frame.rows[row]
                .char_indices()
                .take_while(|(index, _)| *index < byte)
                .count();
            for col in rect.x as usize..usize::from(rect.x + rect.width) {
                assert_eq!(
                    frame.styles[row][col].bg,
                    if (start..start + 3).contains(&col) {
                        inline
                    } else {
                        base
                    },
                    "pass {pass}, row {row}, col {col}: {}",
                    frame.rows[row]
                );
            }
            assert_eq!(
                frame.styles[row][start].fg,
                frame.styles[row][start + 5].fg,
                "inline changed syntax foreground"
            );
            if pass == 0 {
                let col = smelt_buffer::text::byte_to_cell(
                    &frame.rows[row],
                    frame.rows[row].find(marker).unwrap(),
                );
                assert_eq!(frame.styles[row][col].fg, Some(color));
            }
        }
        if pass == 0 {
            app.type_char('L');
        } else if pass == 1 {
            app.run_lua_result(
                r#"
                local spec = smelt.theme.spec('default')
                spec.syntax = 'Catppuccin Mocha'
                spec.groups.SmeltDiffAddBg = {bg = {10, 60, 30}}
                spec.groups.SmeltDiffDeleteBg = {bg = {70, 30, 20}}
                spec.groups.SmeltDiffAddInlineBg = {bg = {30, 110, 50}}
                spec.groups.SmeltDiffDeleteInlineBg = {bg = {120, 50, 40}}
                smelt.theme.apply(spec)
            "#,
            )
            .unwrap();
        }
    }
}

#[test]
fn diff_visual_copy_crosses_materialized_rows_and_esc_leaves_selection_first() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.type_text("3GV50G");
    paint_diff(&mut app);
    let before = app.ui_probe().win(win).unwrap().viewport.unwrap().rect;
    let cursor = app.ui_probe().win(win).unwrap().cursor_abs_row();
    let scroll = app.ui_probe().win(win).unwrap().scroll_top();
    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.type_char('>');
    paint_diff(&mut app);
    assert_eq!(
        app.ui_probe()
            .win(win)
            .unwrap()
            .viewport
            .unwrap()
            .rect
            .width,
        before.width + 4
    );
    drag_diff_divider(&mut app, 4);
    assert_eq!(
        app.ui_probe()
            .win(win)
            .unwrap()
            .viewport
            .unwrap()
            .rect
            .width,
        before.width
    );
    assert_eq!(
        app.ui_probe().win(win).unwrap().vim_mode(),
        VimMode::VisualLine
    );
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), cursor);
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), scroll);
    app.type_char('y');
    assert_eq!(
        app.tui.clipboard.kill_ring.current().text(),
        (0..48)
            .map(|_| "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789")
            .collect::<Vec<_>>()
            .join("\n")
    );
    app.type_text("vkk");
    app.render_silent();
    app.press(KeyCode::Esc);
    assert_eq!(app.ui_probe().win(win).unwrap().vim_mode(), VimMode::Normal);
    app.press(KeyCode::Esc);
    assert!(diff_closed(&app));
}

#[test]
fn diff_preview_index_keys_act_on_hunks_but_not_through_pending_vim_input() {
    let mut app = TestApp::builder().build();
    open_fixture(&mut app, 100);
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.run_config_lua(
        r#"
        index_actions = {}
        smelt.git.stage = function(_, sel, action)
          table.insert(index_actions, (sel.files and "files" or "hunks") .. ":" .. action)
          return true
        end
        "#,
    )
    .unwrap();
    let actions = |app: &mut TestApp| {
        app.eval_lua::<String>("return table.concat(index_actions, ',')")
            .unwrap()
    };
    for prefix in ['y', '3'] {
        for key in ['s', 'u', '-'] {
            app.type_text(&format!("{prefix}{key}"));
            paint_diff(&mut app);
            app.drive_lua_tasks();
            assert_eq!(actions(&mut app), "", "{prefix}{key} changed the index");
            let window = app.ui_probe().win(win).unwrap();
            assert_eq!(window.vim_mode(), VimMode::Normal);
            if !window.vim_state().is_idle() {
                app.press(KeyCode::Esc);
            }
        }
    }
    for visual in ["v", "V"] {
        app.type_text(&format!("{visual}js"));
        app.drive_lua_tasks();
        assert_eq!(
            app.ui_probe().win(win).unwrap().vim_mode(),
            VimMode::Normal,
            "staging leaves {visual}"
        );
    }
    for key in ['s', 'u', '-'] {
        app.type_char(key);
        app.drive_lua_tasks();
    }
    assert_eq!(
        actions(&mut app),
        "hunks:stage,hunks:stage,hunks:stage,hunks:toggle",
        "u is inert on unstaged changes"
    );
}

#[test]
fn diff_wheel_scroll_updates_sidebar_in_both_directions() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    let rect = app.ui_probe().win(win).unwrap().viewport.unwrap().rect;
    let sidebar = sidebar(&app);
    focus_pane(&mut app, win);
    app.type_char('G');
    app.render_silent();
    app.dispatch_ui_window_events(false);
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_row(), 2);
    for _ in 0..8 {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            row: rect.y + 2,
            column: rect.x + 2,
            modifiers: KeyModifiers::NONE,
        })));
        app.render_silent();
        app.dispatch_ui_window_events(false);
    }
    assert_eq!(app.ui_probe().win(sidebar).unwrap().cursor_row(), 1);
}

#[test]
fn diff_closing_and_reload_release_native_documents() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    open_fixture(&mut app, 100);
    let source = Arc::downgrade(
        app.ui_probe()
            .win(preview(&app))
            .unwrap()
            .row_source()
            .unwrap(),
    );
    let scratch = app.ui_probe().win(preview(&app)).unwrap().buf;
    app.type_char('q');
    assert!(app.run_config_lua("collectgarbage('collect')").is_ok());
    assert!(source.upgrade().is_none(), "closed document retained");
    assert!(
        app.ui_probe().buf(scratch).is_none(),
        "closed projection retained"
    );
    open_fixture(&mut app, 100);
    let source = Arc::downgrade(
        app.ui_probe()
            .win(preview(&app))
            .unwrap()
            .row_source()
            .unwrap(),
    );
    let scratch = app.ui_probe().win(preview(&app)).unwrap().buf;
    app.run_prompt_command("/reload");
    app.wait_for_workspace();
    assert!(diff_closed(&app));
    assert!(source.upgrade().is_none(), "reloaded document retained");
    assert!(
        app.ui_probe().buf(scratch).is_none(),
        "reloaded projection retained"
    );
    open_fixture(&mut app, 10);
}

#[test]
fn native_document_windows_share_storage_not_viewports_and_detach_cleanly() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_lua_result(r#"
        local source = smelt.document.text(string.rep('alpha 界\n', 100) .. 'last')
        assert(source:row_count() == 101)
        left = smelt.win.new(smelt.buf.new(), { name = 'doc.left', vim_enabled = true })
        right = smelt.win.new(smelt.buf.new(), { name = 'doc.right', vim_enabled = true })
        left:document(source)
        right:document(source)
        smelt.overlay.new({ width = '90%', height = '80%', modal = true,
            layout = smelt.ui.hbox({ { smelt.ui.leaf(left), width = '50%' }, { smelt.ui.leaf(right), width = 'fill' } }) })
        left:focus()
    "#).unwrap();
    app.render_silent();
    let left = app.ui_probe().named_win("doc.left").unwrap();
    let right = app.ui_probe().named_win("doc.right").unwrap();
    assert!(Arc::ptr_eq(
        app.ui_probe().win(left).unwrap().row_source().unwrap(),
        app.ui_probe().win(right).unwrap().row_source().unwrap()
    ));
    app.type_char('G');
    let frame = app.render_to_frame().text();
    assert!(frame.contains("last"), "{frame}");
    assert_eq!(app.ui_probe().win(right).unwrap().scroll_top(), 0);
    assert!(app.ui_probe().win(left).unwrap().scroll_top() > 80);
    app.run_lua_result("right:set_cursor(100)").unwrap();
    app.render_silent();
    assert_eq!(app.ui_probe().win(right).unwrap().cursor_abs_row(), 99);
    app.run_lua_result("right:move_cursor(-90)").unwrap();
    app.render_silent();
    assert_eq!(app.ui_probe().win(right).unwrap().cursor_abs_row(), 9);
    assert!(
        app.run_lua("left:document(nil); left:buf():set_lines({'detached'}); left:set_cursor(1)")
    );
    let frame = app.render_to_frame().text();
    assert!(frame.contains("detached"), "{frame}");
    assert!(app.ui_probe().win(left).unwrap().row_source().is_none());
    assert_eq!(
        app.ui_probe()
            .win(right)
            .unwrap()
            .row_source()
            .unwrap()
            .snapshot()
            .total_rows,
        101
    );
}

#[test]
fn diff_context_fold_expands_and_resize_keeps_virtual_projection() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    assert!(app
        .run_config_lua(
            r#"
        local patch = 'diff --git a/fold.rs b/fold.rs\n@@ -1,101 +1,101 @@\n'
          .. string.rep(' context\n', 100) .. '-old\n+new\n'
        smelt.git.diff = function() return { diff = smelt.diff.parse(patch) } end
        smelt.cmd.run('diff')
    "#
        )
        .is_ok());
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("▶ 94 unchanged lines"), "{frame}");
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.type_text("6G");
    app.press(KeyCode::Enter);
    assert!(app
        .render_to_frame()
        .text()
        .contains("▼ 94 unchanged lines"));
    assert_eq!(
        app.ui_probe()
            .win(win)
            .unwrap()
            .row_source()
            .unwrap()
            .snapshot()
            .total_rows,
        105
    );
    app.set_terminal_size(70, 18);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("context"), "{frame}");
    let buf = app.ui_probe().win(win).unwrap().buf;
    assert!(app.ui_probe().buf(buf).unwrap().line_count() < 18);
    app.type_char('q');
    assert!(diff_closed(&app));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_command_loads_real_git_worktree_and_refreshes() {
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    std::fs::write(root.path().join("untracked.rs"), "first local change\n").unwrap();
    let mut app = TestApp::builder().with_cwd(root.path()).build();
    app.set_terminal_size(110, 28);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    assert!(app.render_to_frame().text().contains("loading"));
    async fn wait(app: &mut TestApp, text: &str) {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            app.feed_one(SourceEvent::LuaWakeup);
            if app.render_to_frame().text().contains(text) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{}",
                app.render_to_frame().text()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    wait(&mut app, "first local change").await;
    std::fs::write(root.path().join("untracked.rs"), "refreshed local change\n").unwrap();
    app.type_char('r');
    wait(&mut app, "refreshed local change").await;
    app.press(KeyCode::Esc);
    assert!(diff_closed(&app));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_large_worktree_is_usable_without_waiting_for_all_syntax() {
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let source: String = (0..1_000_000)
        .map(|i| format!("let value_{i} = compute({i}, \"hello\");\n"))
        .collect();
    std::fs::write(root.path().join("large.rs"), source).unwrap();
    std::fs::write(
        root.path().join("z_last.py"),
        "result = compute(42, \"last file\")\n",
    )
    .unwrap();
    let mut app = TestApp::builder().with_cwd(root.path()).build();
    app.set_terminal_size(120, 40);
    let start = std::time::Instant::now();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    let loaded = loop {
        app.feed_one(SourceEvent::LuaWakeup);
        if app.render_to_frame().text().contains("let value_0") {
            break true;
        }
        if start.elapsed() > Duration::from_secs(60) {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    if !loaded {
        app.press(KeyCode::Esc);
    }
    assert!(
        loaded,
        "million-line diff was still loading after {:?}",
        start.elapsed()
    );
    app.type_text("900000G");
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    click_diff_row(&mut app, sidebar, 2);
    assert!(app.render_to_frame().text().contains("last file"));
    assert!(app.ui_probe().win(preview(&app)).unwrap().cursor_abs_row() > 1_000_000);
    let deadline = smelt_test_support::wait::deadline();
    let highlighted = loop {
        app.feed_one(SourceEvent::LuaWakeup);
        app.render_silent();
        let buf = app
            .ui_probe()
            .buf(app.ui_probe().win(preview(&app)).unwrap().buf)
            .unwrap();
        let row = buf
            .lines()
            .iter()
            .position(|line| line.contains("last file"))
            .unwrap();
        if buf.highlights_at(row).len() > 3 {
            break true;
        }
        if std::time::Instant::now() > deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    app.press(KeyCode::Esc);
    assert!(
        highlighted,
        "a distant seek starved syntax for the newly selected file"
    );
}

#[test]
fn diff_ctrl_j_k_show_prefetched_syntax_on_the_first_neighbor_frame() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(
        r#"
        local patch = ''
        for _, file in ipairs({'a.rs', 'b.rs', 'c.rs'}) do
            patch = patch .. 'diff --git a/' .. file .. ' b/' .. file .. '\n@@ -0,0 +1,300 @@\n'
                .. string.rep('+let value = compute(42, "hello");\n', 300)
        end
        local diff = smelt.diff.parse(patch)
        first_source_row = diff:file_row(1) + 1
        last_source_row = diff:file_row(3) + 1
        smelt.git.diff = function() return {diff = diff} end
        smelt.cmd.run('diff')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    let source = app
        .ui_probe()
        .win(preview(&app))
        .unwrap()
        .row_source()
        .unwrap()
        .clone();
    let globals = app.lua_probe().lua.globals();
    let first = globals.get::<u64>("first_source_row").unwrap();
    let last = globals.get::<u64>("last_source_row").unwrap();
    let deadline = smelt_test_support::wait::deadline();
    // Cache-only reads cannot request highlighting. Neither neighbor is visible.
    while [first, last].into_iter().any(|row| {
        source.rows(row..row + 1, app.ui_probe().theme())[0]
            .spans
            .len()
            <= 3
    }) {
        assert!(
            std::time::Instant::now() < deadline,
            "adjacent file syntax was not prefetched"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !source.is_pending(),
        "speculative prefetch kept the UI pending"
    );
    for key in ['j', 'k', 'k'] {
        app.press_mod(KeyCode::Char(key), KeyModifiers::CONTROL);
        app.render_silent();
        let buffer = app
            .ui_probe()
            .buf(app.ui_probe().win(preview(&app)).unwrap().buf)
            .unwrap();
        let row = buffer
            .lines()
            .iter()
            .position(|line| line.contains("compute"))
            .unwrap();
        assert!(
            buffer.highlights_at(row).len() > 3,
            "neighbor displayed an unhighlighted first frame"
        );
    }
    app.press(KeyCode::Esc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_stage_with_failed_refresh_keeps_a_stale_view_until_refreshed() {
    let root = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    std::fs::write(root.path().join("file.rs"), "first version\n").unwrap();
    let mut app = TestApp::builder().with_cwd(root.path()).build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(
        r#"
        local index = smelt.git.stage
        smelt.git.stage = function(...)
            index_result, index_error = index(...)
            index_done = true
            return index_result, index_error
        end
    "#,
    )
    .unwrap();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    let deadline = smelt_test_support::wait::deadline();
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        if app.render_to_frame().text().contains("first version") {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    git(&[
        "config",
        "diff.orderFile",
        root.path().join("missing-order").to_str().unwrap(),
    ]);
    app.type_char('s');
    while !app
        .lua_probe()
        .lua
        .globals()
        .get::<bool>("index_done")
        .unwrap_or(false)
    {
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(git(&["show", ":file.rs"]), "first version\n");
    app.run_lua_result("assert(index_result == true, index_error)")
        .unwrap();
    // The snapshot load after the change fails: the view stays, marked stale.
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        let frame = app.render_to_frame().text();
        if frame.contains("stale") {
            assert!(frame.contains("first version"), "{frame}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{frame}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A stale view still acts on the files it shows, as an unrefreshed one
    // does. Here Git fails the change as it fails the load.
    std::fs::write(root.path().join("file.rs"), "second version\n").unwrap();
    app.run_lua_result("index_done = false").unwrap();
    app.type_char('s');
    while !app
        .lua_probe()
        .lua
        .globals()
        .get::<bool>("index_done")
        .unwrap_or(false)
    {
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    app.run_lua_result(
        "assert(index_result == nil and index_error:find('orderfile'), index_error)",
    )
    .unwrap();
    assert_eq!(git(&["show", ":file.rs"]), "first version\n");
    git(&["config", "--unset", "diff.orderFile"]);
    app.type_char('r');
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        let frame = app.render_to_frame().text();
        if frame.contains("second version") && !frame.contains("stale") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{frame}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    app.press(KeyCode::Esc);
}

#[test]
fn diff_refresh_failure_keeps_the_previous_snapshot_visible() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    app.run_lua_result("smelt.git.diff = function() return nil, 'refresh unavailable' end")
        .unwrap();
    app.type_char('r');
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("first.rs"),
        "previous snapshot discarded:\n{frame}"
    );
    assert!(
        frame.contains("stale"),
        "stale snapshot is not identified:\n{frame}"
    );
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.type_char('G');
    assert!(app.render_to_frame().text().contains("last change"));
}

#[test]
fn diff_refresh_preserves_expanded_context_and_source_position() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_config_lua(
        r#"
        local patch = 'diff --git a/fold.rs b/fold.rs\n@@ -1,101 +1,101 @@\n'
            .. string.rep(' context\n', 100) .. '-old\n+new\n'
        smelt.git.diff = function() return {diff = smelt.diff.parse(patch)} end
        smelt.cmd.run('diff')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.type_text("6G");
    app.press(KeyCode::Enter);
    app.type_text("40G");
    let before = app.ui_probe().win(win).unwrap().cursor_abs_row();
    app.type_char('r');
    app.drive_lua_tasks();
    app.render_silent();
    let window = app.ui_probe().win(win).unwrap();
    assert_eq!(
        window.row_source().unwrap().snapshot().total_rows,
        105,
        "refresh collapsed expanded context"
    );
    assert_eq!(window.cursor_abs_row(), before);
}

#[test]
fn diff_refresh_preserves_hunk_added_deleted_and_no_newline_rows() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        local patch = 'diff --git a/source.rs b/source.rs\n@@ -1,2 +1,3 @@\n first\n-old\n+new\n+added\n\\ No newline at end of file\n'
        smelt.git.diff = function() return {diff = smelt.diff.parse(patch)} end
        smelt.cmd.run('diff')
    "#).unwrap();
    app.drive_lua_tasks();
    let win = preview(&app);
    focus_pane(&mut app, win);
    for row in 0..7 {
        app.type_text(&format!("{}G", row + 1));
        assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), row);
        app.type_char('r');
        app.drive_lua_tasks();
        app.render_silent();
        assert_eq!(
            app.ui_probe().win(win).unwrap().cursor_abs_row(),
            row,
            "refresh moved row {row}"
        );
    }
}

#[test]
fn native_documents_do_not_overwrite_a_shared_backing_buffer() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_lua_result(r#"
        shared = smelt.buf.new()
        shared:set_lines({'original buffer'})
        left = smelt.win.new(shared, {name = 'doc.left', vim_enabled = true})
        right = smelt.win.new(shared, {name = 'doc.right', vim_enabled = true})
        local source = smelt.document.text('first row\n' .. string.rep('middle\n', 100) .. 'last row')
        left:document(source)
        right:document(source)
        smelt.overlay.new({width = 90, height = 18, modal = true,
            layout = smelt.ui.split('horizontal'):layout(smelt.ui.leaf(left), smelt.ui.leaf(right))})
        left:focus()
    "#).unwrap();
    app.render_silent();
    app.type_char('G');
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("first row") && frame.contains("last row"),
        "document viewports overwrite each other:\n{frame}"
    );
    let left = app.ui_probe().named_win("doc.left").unwrap();
    let right = app.ui_probe().named_win("doc.right").unwrap();
    let scratch = [
        app.ui_probe().win(left).unwrap().buf,
        app.ui_probe().win(right).unwrap().buf,
    ];
    assert_ne!(scratch[0], scratch[1]);
    let backing = app.ui_probe().win(left).unwrap().backing_buffer();
    assert_eq!(app.ui_probe().win(right).unwrap().backing_buffer(), backing);
    assert!(
        app.tui.ui.buf_destroy(backing).is_none(),
        "destroyed a retained backing buffer"
    );
    assert!(
        app.tui.ui.buf_destroy(scratch[0]).is_none(),
        "destroyed a live native projection"
    );
    let config = app.ui_probe().win(left).unwrap().config().clone();
    assert!(
        app.tui.ui.win_open_split(scratch[0], config).is_none(),
        "shared native projection storage"
    );
    app.run_lua_result("assert(left:buf() == shared); left:document(nil); right:document(nil)")
        .unwrap();
    let frame = app.render_to_frame().text();
    assert_eq!(
        frame.matches("original buffer").count(),
        2,
        "detaching did not restore the original buffer:\n{frame}"
    );
    for buf in scratch {
        assert!(
            app.ui_probe().buf(buf).is_none(),
            "detached projection leaked"
        );
    }
    assert!(app.ui_probe().win(left).unwrap().wrap());
    assert!(!app
        .ui_probe()
        .win(left)
        .unwrap()
        .surface()
        .is_readonly_text());
}

#[test]
fn native_view_demand_tracks_mounts_and_copy_uses_each_window_width() {
    use smelt_buffer::document::{
        DocumentRow, DocumentSnapshot, DocumentViewport, RowSource, ViewId,
    };
    use smelt_edit::{DocPosition, DocRange};
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Source(Mutex<HashMap<ViewId, DocumentViewport>>);
    impl RowSource for Source {
        fn snapshot(&self) -> DocumentSnapshot {
            DocumentSnapshot {
                generation: 0,
                total_rows: 1000,
            }
        }
        fn rows(&self, _: std::ops::Range<u64>, _: &smelt_core::theme::Theme) -> Vec<DocumentRow> {
            panic!("window width missing")
        }
        fn prepare(&self, id: ViewId, viewport: &DocumentViewport) {
            self.0.lock().unwrap().insert(id, viewport.clone());
        }
        fn viewport_rows(
            &self,
            viewport: &DocumentViewport,
            _: &smelt_core::theme::Theme,
        ) -> Vec<DocumentRow> {
            (viewport.rows.start..viewport.rows.end.min(1000))
                .map(|_| DocumentRow {
                    text: format!("width {}", viewport.width),
                    ..Default::default()
                })
                .collect()
        }
        fn release(&self, id: ViewId) {
            self.0.lock().unwrap().remove(&id);
        }
        fn line_number_bounds(&self) -> Option<smelt_buffer::buffer::SourceLine> {
            Some(smelt_buffer::buffer::SourceLine::Linear { lineno: 1000 })
        }
    }
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_lua_result(r#"
        left = smelt.win.new(smelt.buf.new(), {name = 'doc.left', gutter = 'line_numbers'})
        right = smelt.win.new(smelt.buf.new(), {name = 'doc.right', gutter = 'line_numbers'})
        local ui = smelt.ui
        function mount(mode)
            local body = mode == 'right' and ui.leaf(right)
                or mode == 'zero' and ui.vbox({{ui.leaf(left), height = 0}, {ui.leaf(right), height = 'fill'}})
                or ui.split('horizontal', {size = 25}):layout(ui.leaf(left), ui.leaf(right))
            surface = smelt.overlay.new({name = 'documents', width = 90, height = 18, layout = body})
        end
        mount('both')
    "#).unwrap();
    let left = app.ui_probe().named_win("doc.left").unwrap();
    let right = app.ui_probe().named_win("doc.right").unwrap();
    let source = Arc::new(Source::default());
    app.tui.ui.set_window_document(left, Some(source.clone()));
    app.tui.ui.set_window_document(right, Some(source.clone()));
    app.render_silent();
    let demands = source.0.lock().unwrap().clone();
    assert_eq!(demands.len(), 2);
    for win in [left, right] {
        let width = app
            .ui_probe()
            .win(win)
            .unwrap()
            .viewport
            .unwrap()
            .columns
            .text_width;
        let window = app.ui_probe().win(win).unwrap();
        assert_eq!(window.viewport.unwrap().columns.gutter_width, 6);
        assert_eq!(
            app.ui_probe().buf(window.buf).unwrap().lines()[0],
            format!("width {width}"),
            "first frame used the width before reserving the gutter"
        );
        assert!(demands.values().any(|viewport| viewport.width == width));
        let copy = app
            .tui
            .ui
            .display_document(win)
            .unwrap()
            .copy_range(
                DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 0,
                    },
                    end: DocPosition {
                        row: 700,
                        byte_col: 0,
                    },
                },
                smelt_edit::BlockMarkdown::default(),
            )
            .unwrap();
        assert_eq!(
            copy.kill_ring.text(),
            vec![format!("width {width}"); 700].join("\n")
        );
    }
    assert_eq!(
        *source.0.lock().unwrap(),
        demands,
        "copy changed syntax demand"
    );
    for mode in ["right", "both", "zero", "both"] {
        app.run_lua_result(&format!("mount('{mode}')")).unwrap();
        app.render_silent();
        assert_eq!(
            source.0.lock().unwrap().len(),
            if mode == "both" { 2 } else { 1 },
            "{mode}"
        );
    }
    app.run_lua_result("surface:close(); left:close(); right:close()")
        .unwrap();
    assert!(source.0.lock().unwrap().is_empty());
}

#[test]
fn diff_tree_handles_have_independent_folds_and_widths() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(r#"
        local diff = smelt.diff.parse('diff --git a/src/long_filename.rs b/src/long_filename.rs\n@@ -1 +1 @@\n-old\n+new\n')
        tree_left, tree_right = diff:tree(), diff:tree()
        tree_left:width(22)
        tree_right:width(48)
        left = smelt.win.new(smelt.buf.new(), {name = 'tree.left', surface = 'list_inert'})
        right = smelt.win.new(smelt.buf.new(), {name = 'tree.right', surface = 'list_inert'})
        left:document(tree_left:document())
        right:document(tree_right:document())
        smelt.overlay.new({width = 100, height = 18, modal = true,
            layout = smelt.ui.split('horizontal', {size = 30}):layout(smelt.ui.leaf(left), smelt.ui.leaf(right))})
        tree_left:toggle(2)
    "#).unwrap();
    let frame = app.render_to_frame().text();
    assert_eq!(
        frame.matches("long_filename.rs").count(),
        1,
        "collapsing one tree affected the other:\n{frame}"
    );
    app.run_lua_result("assert(#tree_left:collapsed() == 1); assert(#tree_right:collapsed() == 0)")
        .unwrap();
}

#[test]
fn diff_empty_error_and_close_while_loading() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    assert!(app.run_lua(
        r#"
        smelt.git.diff = function() return { diff = smelt.diff.parse('') } end
        smelt.cmd.run('diff')
    "#
    ));
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("clean"), "{frame}");
    assert!(!frame.contains("empty"), "{frame}");
    assert!(
        frame.contains("unstaged none") && frame.contains(" staged none"),
        "{frame}"
    );
    assert!(frame.contains("r refresh"), "{frame}");
    app.type_char('q');
    assert!(app.run_lua(
        r#"
        smelt.git.diff = function() return nil, 'not a git repository' end
        smelt.cmd.run('diff')
    "#
    ));
    app.drive_lua_tasks();
    assert!(app
        .render_to_frame()
        .text()
        .contains("not a git repository"));
    app.type_char('q');
    assert!(app.run_lua(
        r#"
        smelt.git.diff = function() smelt.sleep(10000); error('closed load resumed') end
        smelt.cmd.run('diff')
    "#
    ));
    app.drive_lua_tasks();
    app.press(KeyCode::Esc);
    app.feed_one(SourceEvent::Tick(20000));
    assert!(diff_closed(&app));
}

#[test]
fn diff_lists_files_while_their_patches_load() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_config_lua(
        r#"
        local function file(name, body) return 'diff --git a/' .. name .. ' b/' .. name .. '\n' .. body end
        local first, second = '@@ -1 +1 @@\n-old\n+first line\n', '@@ -1 +1 @@\n-old\n+second line\n'
        smelt.git.diff = function(opts)
            if opts.patches == false then
                return { root = '.', diff = smelt.diff.parse(file('a.rs', '') .. file('b.rs', '')) }
            end
            while not finish do smelt.sleep(10) end
            if finish == 'fail' then return nil, 'no patches' end
            return { root = '.', diff = smelt.diff.parse(file('a.rs', first) .. file('b.rs', second)) }
        end
        "#,
    )
    .unwrap();
    let mut finish = |outcome: &str| {
        app.run_config_lua("finish = nil; smelt.cmd.run('diff')")
            .unwrap();
        app.settle_lua();
        let listed = app.render_to_frame().text();
        assert!(listed.contains("a.rs") && listed.contains("b.rs"));
        assert!(listed.contains("loading") && !listed.contains("line"));
        app.type_char('j');
        app.run_config_lua(&format!("finish = '{outcome}'"))
            .unwrap();
        app.feed_one(SourceEvent::Tick(20));
        app.drive_lua_tasks();
        let cursor = app.ui_probe().win(sidebar(&app)).unwrap().cursor_abs_row();
        let frame = app.render_to_frame().text();
        app.type_char('q');
        (cursor, frame)
    };
    let (cursor, frame) = finish("load");
    assert_eq!(cursor, 2, "the cursor stays on the second file");
    assert!(frame.contains("second line"), "{frame}");
    let (_, frame) = finish("fail");
    assert!(frame.contains("load failed: no patches"), "{frame}");
}

/// A deterministic allocation guard accompanies the timed benchmark below:
/// million-line navigation must never rebuild a million buffer/Lua rows.
#[test]
fn diff_million_line_viewport_has_bounded_frame_allocations() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    open_fixture(&mut app, 1_000_000);
    let win = preview(&app);
    for key in ['G', 'k', 'j', 'h', 'l', 'H', 'L', '<', '>', '='] {
        let before = smelt_perf::alloc::thread_snapshot();
        if matches!(key, '<' | '>' | '=') {
            app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
        }
        app.type_char(key);
        app.render_silent();
        app.dispatch_ui_window_events(false);
        app.render_silent();
        let after = smelt_perf::alloc::thread_snapshot();
        assert!(
            after.1.saturating_sub(before.1) < 2_000_000,
            "{key}: frame allocated {} bytes",
            after.1.saturating_sub(before.1)
        );
        let window = app.ui_probe().win(win).unwrap();
        assert!(app.ui_probe().buf(window.buf).unwrap().line_count() <= 40);
    }
}

#[test]
fn diff_many_file_tree_keeps_folder_frames_bounded() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    app.run_lua_result(
        r#"
        local patches = {}
        for i = 1, 10000 do
            local path = string.format('group%03d/file%04d.rs', math.floor((i - 1) / 10), i)
            patches[i] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+line\n', path, path)
        end
        smelt.git.diff = function() return {diff = smelt.diff.parse(table.concat(patches))} end
        smelt.cmd.run('diff')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let sidebar = sidebar(&app);
    for _ in 0..2 {
        let before = smelt_perf::alloc::thread_snapshot();
        let start = std::time::Instant::now();
        click_diff_row(&mut app, sidebar, 1);
        let allocated = smelt_perf::alloc::thread_snapshot()
            .1
            .saturating_sub(before.1);
        assert!(
            allocated < 2_000_000,
            "folder toggle: {:?}, {allocated} allocated bytes",
            start.elapsed()
        );
        let window = app.ui_probe().win(sidebar).unwrap();
        assert!(app.ui_probe().buf(window.buf).unwrap().line_count() <= 40);
        assert!(window.row_source().unwrap().snapshot().total_rows >= 10000);
    }
}

/// Focus the diff pane `win`, switching panes when the other one has focus.
fn focus_pane(app: &mut TestApp, win: WinId) {
    if app.ui_probe().focus() != Some(win) {
        switch_pane(app);
    }
    assert_eq!(app.ui_probe().focus(), Some(win));
}

/// `Ctrl-W w`: move focus to the other diff pane.
fn switch_pane(app: &mut TestApp) {
    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.type_char('w');
    paint_diff(app);
}

fn paint_diff(app: &mut TestApp) {
    app.render_silent();
    app.dispatch_ui_window_events(false);
    app.render_silent();
}

fn wheel_diff(app: &mut TestApp, win: WinId, down: bool) {
    let rect = app.ui_probe().win(win).unwrap().viewport.unwrap().rect;
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        },
        row: rect.y + 2,
        column: rect.x + 3,
        modifiers: KeyModifiers::NONE,
    })));
    paint_diff(app);
}

/// Bring a tree row on screen before timing its actual mouse interaction.
fn show_tree_row(app: &mut TestApp, win: WinId, row: usize) -> u16 {
    let window = app.ui_probe().win(win).unwrap();
    let rect = window.viewport.unwrap().rect;
    let delta = row as isize - window.scroll_top() as isize;
    app.scroll_at(rect.x + 3, rect.y, delta);
    paint_diff(app);
    (row as u64 - app.ui_probe().win(win).unwrap().scroll_top()) as u16
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timed benchmark: cargo xtask bench diff"]
async fn diff_loading_benchmark() {
    for (count, file_count, tracked) in [
        (10_000, 2, false),
        (1_000_000, 2, false),
        (1_000_000, 1000, false),
        (1_000_000, 1000, true),
        (1_000_000, 10_000, false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        let paths: Vec<_> = (0..file_count)
            .map(|file| root.path().join(format!("file{file:04}.rs")))
            .collect();
        if tracked {
            git(&["config", "user.name", "test"]);
            git(&["config", "user.email", "test@example.invalid"]);
            for path in &paths {
                std::fs::write(path, "").unwrap();
            }
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
        }
        for (file, path) in paths.iter().enumerate() {
            let source: String = (0..count / file_count)
                .map(|line| format!("let value_{file}_{line} = compute({line}, \"hello\");\n"))
                .collect();
            std::fs::write(path, source).unwrap();
        }
        let mut app = TestApp::builder().with_cwd(root.path()).build();
        app.set_terminal_size(120, 40);
        let start = std::time::Instant::now();
        app.type_text("/diff");
        app.press(KeyCode::Enter);
        loop {
            app.feed_one(SourceEvent::LuaWakeup);
            if app.render_to_frame().text().contains("let value_0_0") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "real Git diff did not become usable"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let usable = start.elapsed();
        app.wait_for_document("smelt.diff.status.preview", Duration::from_secs(5));
        let highlighted = start.elapsed();
        let buf = app
            .ui_probe()
            .buf(app.ui_probe().win(preview(&app)).unwrap().buf)
            .unwrap();
        let row = buf
            .lines()
            .iter()
            .position(|line| line.contains("let value_0_0"))
            .unwrap();
        assert!(
            buf.highlights_at(row).len() > 3,
            "first viewport has no syntax"
        );
        let case = format!(
            "git-{count}-rows-{file_count}-files-{}",
            if tracked { "tracked" } else { "untracked" }
        );
        bench::record_durations("diff", &case, "usable", &[usable]);
        bench::record_durations("diff", &case, "first_syntax", &[highlighted]);
        let win = preview(&app);
        focus_pane(&mut app, win);
        for (key, action) in [('s', "stage"), ('u', "unstage")] {
            if key == 'u' {
                app.type_char('G');
                paint_diff(&mut app);
                let window = app.ui_probe().win(win).unwrap();
                let row = window.cursor_abs_row();
                assert!(window
                    .row_source()
                    .unwrap()
                    .rows(row..row + 1, app.ui_probe().theme())[0]
                    .text
                    .contains("hello"));
            }
            // Both sections keep their header, so the row count never changes;
            // the staged header's file count is what shows the index moved.
            let staged_header = if key == 's' {
                "staged 1"
            } else {
                "staged none"
            };
            let start = std::time::Instant::now();
            app.type_char(key);
            let mut frames = Vec::new();
            let mut max_allocated = 0;
            loop {
                let before = smelt_perf::alloc::thread_snapshot();
                let frame_start = std::time::Instant::now();
                app.feed_one(SourceEvent::LuaWakeup);
                paint_diff(&mut app);
                frames.push(frame_start.elapsed());
                max_allocated = max_allocated.max(
                    smelt_perf::alloc::thread_snapshot()
                        .1
                        .saturating_sub(before.1),
                );
                let sidebar = sidebar(&app);
                let tree = app.ui_probe().win(sidebar).unwrap().row_source().unwrap();
                let rows = tree.rows(0..tree.snapshot().total_rows, app.ui_probe().theme());
                if rows.iter().any(|row| row.text.starts_with(staged_header)) {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(15),
                    "{action} did not update sections: {:?}",
                    rows.iter()
                        .map(|row| row.text.trim_end())
                        .collect::<Vec<_>>()
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            bench::record_durations(
                "diff",
                &case,
                &format!("{action}_elapsed"),
                &[start.elapsed()],
            );
            bench::record_durations("diff", &case, &format!("{action}_frame"), &frames);
            frames.sort();
            let p95 = frames[frames.len() * 95 / 100];
            assert!(
                p95 < Duration::from_millis(16),
                "index operation blocked a frame"
            );
            assert!(
                max_allocated < 2_000_000,
                "index snapshot swap allocated {max_allocated} bytes"
            );
        }
        app.press(KeyCode::Esc);
        if !cfg!(debug_assertions) {
            assert!(
                usable < Duration::from_secs(1),
                "real Git loading exceeded one second"
            );
        }
    }
}

#[test]
#[ignore = "timed benchmark: cargo xtask bench diff"]
fn diff_viewer_benchmark() {
    for (count, file_count, replacement) in [
        (10_000, 2, false),
        (1_000_000, 2, false),
        (1_000_000, 1000, false),
        (1_000_000, 10_000, false),
        (1_000_000, 2, true),
        (1_000_000, 10_000, true),
    ] {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(120, 40);
        let start = std::time::Instant::now();
        let per_file = count / file_count;
        app.run_lua_result(&format!(r#"
            local patches = {{}}
            local sources = {{
                {{ 'rs', '+let value = compute(42, "hello 界"); // local change\n' }},
                {{ 'py', '+value = compute(42, "hello 界") # local change\n' }},
                {{ 'ts', '+const value = compute(42, "hello 界"); // local change\n' }},
                {{ 'lua', '+local value = compute(42, "hello 界") -- local change\n' }},
            }}
            for i = 1, {file_count} do
                local source = sources[(i - 1) % #sources + 1]
                local path = string.format('group%03d/file%04d.%s', math.floor((i - 1) / 10), i, source[1])
                if {replacement} then
                    patches[i] = string.format('diff --git a/%s b/%s\n@@ -1,%d +1,%d @@\n', path, path, {per_file} / 2, {per_file} / 2)
                        .. string.rep(source[2]:gsub('^%+', '-'):gsub('local change', 'previous change'), {per_file} / 2)
                        .. string.rep(source[2], {per_file} / 2)
                else
                    patches[i] = string.format('diff --git a/%s b/%s\n@@ -0,0 +1,{per_file} @@\n', path, path)
                        .. string.rep(source[2], {per_file})
                end
            end
            local diff = smelt.diff.parse(table.concat(patches))
            smelt.git.diff = function() return {{ diff = diff }} end
            smelt.cmd.run('diff')
        "#)).unwrap();
        app.drive_lua_tasks();
        paint_diff(&mut app);
        let load = start.elapsed();
        let win = preview(&app);
        let sidebar = sidebar(&app);
        focus_pane(&mut app, win);
        let total = app
            .ui_probe()
            .win(win)
            .unwrap()
            .row_source()
            .unwrap()
            .snapshot()
            .total_rows;
        assert_eq!(total, (count + file_count * 4 - 2) as u64);
        assert!(app.render_to_frame().text().contains("compute"));
        let case = format!(
            "viewer-{count}-rows-{file_count}-files{}",
            if replacement { "-replaced" } else { "" }
        );
        bench::record_durations("diff", &case, "usable", &[load]);
        for operation in [
            "seek",
            "wheel",
            "file_shortcut",
            "file_click",
            "folder_toggle",
            "split_resize",
            "highlighted_wheel",
        ] {
            if operation == "highlighted_wheel" {
                if app.ui_probe().focus() != Some(win) {
                    switch_pane(&mut app);
                }
                app.type_text("gg");
                paint_diff(&mut app);
                app.wait_for_document("smelt.diff.status.preview", Duration::from_secs(5));
                let buf = app
                    .ui_probe()
                    .buf(app.ui_probe().win(win).unwrap().buf)
                    .unwrap();
                let row = buf
                    .lines()
                    .iter()
                    .position(|line| line.contains("compute"))
                    .unwrap();
                assert!(
                    buf.highlights_at(row).len() > 3,
                    "warm viewport lacks syntax"
                );
                if replacement {
                    let theme = app.ui_probe().theme().clone();
                    let inline_bg = theme
                        .resolve(smelt_core::theme::intern("SmeltDiffDeleteInlineBg"))
                        .bg;
                    assert!(
                        buf.highlights_at(row)
                            .iter()
                            .any(|span| theme.resolve(span.hl).bg == inline_bg),
                        "warm replacement lacks inline highlights"
                    );
                }
            }
            let left = MouseButton::Left;
            let (divider, divider_row) = diff_divider(&app);
            if operation == "split_resize" {
                let press = MouseEventKind::Down(left);
                point_at_diff(&mut app, press, (divider, divider_row));
            }
            let mut samples = Vec::new();
            let mut max_allocated = 0;
            let mut collapsed = std::collections::BTreeSet::new();
            for i in 0..200 {
                let target_file = (i * 617 + 37) % file_count + 1;
                let group = (target_file - 1) / 10;
                let tree_row = if operation == "file_click" || operation == "folder_toggle" {
                    // Fixture metadata locates the target before timing a user's
                    // visible click. Offscreen rows are never materialized to search.
                    let row = if operation == "file_click" {
                        target_file + group + 1
                    } else {
                        group * 11 + 1 - collapsed.range(..group).count() * 10
                    };
                    show_tree_row(&mut app, sidebar, row)
                } else {
                    0
                };
                let before = smelt_perf::alloc::thread_snapshot();
                let start = std::time::Instant::now();
                match operation {
                    "seek" => {
                        let row = (i as u64 * 7919 + total / 2) % total;
                        app.type_text(&format!("{}G", row + 1));
                        paint_diff(&mut app);
                        assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), row);
                    }
                    "wheel" | "highlighted_wheel" => wheel_diff(&mut app, win, i % 20 < 10),
                    "split_resize" => {
                        let column = divider + if i % 2 == 0 { 4 } else { 0 };
                        let drag = MouseEventKind::Drag(left);
                        point_at_diff(&mut app, drag, (column, divider_row));
                        assert_eq!(diff_divider(&app).0, column);
                    }
                    "file_shortcut" => {
                        let focus = app.ui_probe().focus();
                        app.press_mod(
                            KeyCode::Char(if i % 2 == 0 { 'k' } else { 'j' }),
                            KeyModifiers::CONTROL,
                        );
                        paint_diff(&mut app);
                        assert_eq!(app.ui_probe().focus(), focus);
                    }
                    "file_click" => {
                        click_diff_row(&mut app, sidebar, tree_row);
                        assert_eq!(
                            app.ui_probe().win(win).unwrap().cursor_abs_row(),
                            ((target_file - 1) * (per_file + 4)) as u64
                        );
                    }
                    "folder_toggle" => {
                        click_diff_row(&mut app, sidebar, tree_row);
                        if !collapsed.remove(&group) {
                            collapsed.insert(group);
                        }
                        let hidden: usize = collapsed
                            .iter()
                            .map(|group| 10.min(file_count - group * 10))
                            .sum();
                        assert_eq!(
                            app.ui_probe()
                                .win(sidebar)
                                .unwrap()
                                .row_source()
                                .unwrap()
                                .snapshot()
                                .total_rows,
                            (file_count + file_count.div_ceil(10) + 3 - hidden) as u64
                        );
                    }
                    _ => unreachable!(),
                }
                samples.push(start.elapsed());
                let after = smelt_perf::alloc::thread_snapshot();
                max_allocated = max_allocated.max(after.1.saturating_sub(before.1));
                let window = app.ui_probe().win(win).unwrap();
                if operation == "highlighted_wheel" {
                    assert!(!window.row_source().unwrap().is_pending());
                }
                assert!(app.ui_probe().buf(window.buf).unwrap().line_count() <= 40);
            }
            if operation == "split_resize" {
                point_at_diff(&mut app, MouseEventKind::Up(left), (divider, divider_row));
            }
            bench::record_durations("diff", &case, operation, &samples);
            samples.sort();
            assert!(
                samples[190] < Duration::from_millis(16),
                "{operation} exceeded 60fps budget"
            );
            assert!(
                max_allocated < 2_000_000,
                "{operation} allocated {max_allocated} bytes"
            );
        }
    }
}

/// Real Rust sources from this workspace, so syntax, inline word diffs and
/// folds see production-shaped text instead of one repeated line.
fn workspace_sources() -> Vec<(String, String)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut paths = Vec::new();
    walk(&root.join("crates"), &mut paths);
    paths
        .into_iter()
        .map(|path| {
            let name = path.strip_prefix(&root).unwrap().display().to_string();
            (name, std::fs::read_to_string(path).unwrap())
        })
        .collect()
}

/// Full-context Git patch (as `/diff` requests) for one file; `edit` returns
/// the new text of changed lines.
fn full_context_patch(
    path: &str,
    lines: &[&str],
    edit: impl Fn(usize, &str) -> Option<String>,
) -> String {
    let mut body = String::new();
    let (mut old, mut new) = (0, 0);
    for (index, line) in lines.iter().enumerate() {
        match edit(index, line) {
            Some(changed) => {
                body.push_str(&format!("-{line}\n+{changed}\n"));
            }
            None => {
                body.push_str(&format!(" {line}\n"));
            }
        }
        old += 1;
        new += 1;
    }
    format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{old} +1,{new} @@\n{body}"
    )
}

fn added_patch(path: &str, lines: &[&str]) -> String {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Multi-million-row working-tree diff shaped like a large refactor.
fn interaction_fixture() -> String {
    let sources = workspace_sources();
    let all: String = sources.iter().map(|(_, text)| text.as_str()).collect();
    let lines: Vec<&str> = all.lines().collect();
    let mut patch = String::new();
    // Sparse edits in full context: long folds with occasional hunks.
    patch += &full_context_patch("big/sparse.rs", &lines, |i, line| {
        (i % 400 == 0).then(|| format!("{line} // touched"))
    });
    // Dense rename: inline word diffs on every `self.` line.
    patch += &full_context_patch("big/rename.rs", &lines, |_, line| {
        line.contains("self.")
            .then(|| line.replace("self.", "this."))
    });
    // Large new files: every row is visible, nothing folds.
    for copy in 0..3 {
        patch += &added_patch(&format!("big/new_{copy}.rs"), &lines);
    }
    // A wide tree of small edits.
    for (path, text) in &sources {
        let lines: Vec<&str> = text.lines().collect();
        patch += &full_context_patch(&format!("tree/{path}"), &lines, |i, line| {
            (i % 97 == 13).then(|| format!("{line} // review"))
        });
    }
    patch
}

/// Visible code rows the user can see without syntax colours yet.
fn uncoloured_code_rows(app: &TestApp, win: WinId) -> usize {
    let buf = app
        .ui_probe()
        .buf(app.ui_probe().win(win).unwrap().buf)
        .unwrap();
    buf.lines()
        .iter()
        .enumerate()
        .filter(|(row, line)| {
            let code = line
                .strip_prefix("+ ")
                .or_else(|| line.strip_prefix("- "))
                .or_else(|| line.strip_prefix("  "));
            code.is_some_and(|code| code.chars().any(|c| c.is_alphanumeric()))
                && buf.highlights_at(*row).len() <= 2
        })
        .count()
}

fn wait_for_colours(app: &mut TestApp, win: WinId, timeout: Duration) -> Option<Duration> {
    let start = std::time::Instant::now();
    loop {
        paint_diff(app);
        if uncoloured_code_rows(app, win) == 0 {
            return Some(start.elapsed());
        }
        if start.elapsed() > timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
        app.feed_one(SourceEvent::LuaWakeup);
    }
}

fn summarize(metric: &str, samples: Vec<Duration>) {
    bench::record_durations("diff", "interaction", metric, &samples);
}

/// What users do in a huge diff: fling the wheel, hold keys, page, jump,
/// drag the scrollbar and search. Reports frame cost, how long seeks stay
/// uncoloured, and how often continuous scrolling shows plain rows.
#[test]
#[ignore = "timed benchmark: cargo xtask bench diff"]
fn diff_interaction_benchmark() {
    let patch = interaction_fixture();
    let dir = tempfile::tempdir().unwrap();
    let patch_path = dir.path().join("fixture.patch");
    std::fs::write(&patch_path, &patch).unwrap();
    let mut app = TestApp::builder().build();
    app.set_terminal_size(200, 55);
    let start = std::time::Instant::now();
    app.run_lua_result(&format!(
        r#"
        local diff = smelt.diff.parse(assert(smelt.fs.read({:?})))
        smelt.git.diff = function() return {{ diff = diff }} end
        smelt.cmd.run('diff')
    "#,
        patch_path.display().to_string()
    ))
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let win = preview(&app);
    let total = app
        .ui_probe()
        .win(win)
        .unwrap()
        .row_source()
        .unwrap()
        .snapshot()
        .total_rows;
    bench::record_durations("diff", "interaction", "usable", &[start.elapsed()]);
    let mut rng = 0x2545F4914F6CDD1Du64;
    let mut random = move |bound: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % bound
    };
    let frame = |app: &mut TestApp, action: &mut dyn FnMut(&mut TestApp)| {
        let start = std::time::Instant::now();
        action(app);
        paint_diff(app);
        start.elapsed()
    };

    // Frame cost: each step is one terminal-loop iteration, without waiting
    // for background syntax.
    let rect = app.ui_probe().win(win).unwrap().viewport.unwrap().rect;
    let wheel = |app: &mut TestApp, down: bool| {
        for _ in 0..8 {
            app.tui.dispatch_terminal_event(Event::Mouse(MouseEvent {
                kind: if down {
                    MouseEventKind::ScrollDown
                } else {
                    MouseEventKind::ScrollUp
                },
                row: rect.y + 2,
                column: rect.x + 3,
                modifiers: KeyModifiers::NONE,
            }));
        }
        app.dispatch_ui_window_events(false);
    };
    let samples = (0..300)
        .map(|i| frame(&mut app, &mut |app| wheel(app, i % 100 < 50)))
        .collect();
    summarize("wheel_burst8", samples);
    let samples = (0..300)
        .map(|i| {
            frame(&mut app, &mut |app| {
                app.type_char(if i % 100 < 50 { 'j' } else { 'k' })
            })
        })
        .collect();
    summarize("held_jk", samples);
    let samples = (0..200)
        .map(|i| {
            frame(&mut app, &mut |app| {
                app.press_mod(
                    KeyCode::Char(if i % 80 < 40 { 'd' } else { 'u' }),
                    KeyModifiers::CONTROL,
                )
            })
        })
        .collect();
    summarize("ctrl_du", samples);
    let samples = (0..200)
        .map(|_| {
            let row = random(total) + 1;
            frame(&mut app, &mut |app| app.type_text(&format!("{row}G")))
        })
        .collect();
    summarize("random_jump", samples);
    let samples = (0..100)
        .map(|i| {
            let row = rect.y + (i * 7 % rect.height as u64) as u16;
            frame(&mut app, &mut |app| {
                for kind in [
                    MouseEventKind::Down(MouseButton::Left),
                    MouseEventKind::Up(MouseButton::Left),
                ] {
                    app.tui.dispatch_terminal_event(Event::Mouse(MouseEvent {
                        kind,
                        row,
                        column: rect.x + rect.width - 1,
                        modifiers: KeyModifiers::NONE,
                    }));
                }
                app.dispatch_ui_window_events(false);
            })
        })
        .collect();
    summarize("scrollbar_click", samples);

    // Time to colour: how long a freshly revealed viewport stays plain.
    let mut seeks = Vec::new();
    let mut stalled = 0;
    for _ in 0..12 {
        let row = random(total) + 1;
        app.type_text(&format!("{row}G"));
        match wait_for_colours(&mut app, win, Duration::from_secs(30)) {
            Some(elapsed) => seeks.push(elapsed),
            None => stalled += 1,
        }
    }
    if !seeks.is_empty() {
        summarize("seek_to_colours", seeks);
    }
    bench::record(
        "diff",
        "interaction",
        "seeks_never_coloured",
        "count",
        &[f64::from(stalled)],
    );

    // Continuous scrolling at a 60 Hz cadence from a coloured start: the
    // share of frames that show plain code rows is what reads as stutter.
    for (label, step) in [("ctrl_d", None), ("wheel8", Some(()))] {
        app.type_text("gg");
        wait_for_colours(&mut app, win, Duration::from_secs(30));
        let (mut plain_frames, mut plain_rows, frames) = (0, 0, 180);
        for _ in 0..frames {
            let tick = std::time::Instant::now();
            if step.is_some() {
                wheel(&mut app, true);
            } else {
                app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL);
            }
            app.feed_one(SourceEvent::LuaWakeup);
            paint_diff(&mut app);
            let plain = uncoloured_code_rows(&app, win);
            plain_frames += usize::from(plain > 0);
            plain_rows += plain;
            std::thread::sleep(Duration::from_micros(16_667).saturating_sub(tick.elapsed()));
        }
        let share = plain_frames as f64 * 100.0 / f64::from(frames);
        bench::record(
            "diff",
            "interaction",
            &format!("{label}_plain_frames"),
            "%",
            &[share],
        );
        bench::record(
            "diff",
            "interaction",
            &format!("{label}_plain_rows"),
            "rows/frame",
            &[plain_rows as f64 / f64::from(frames)],
        );
    }

    // Search is incremental: every query keystroke scans on the UI thread, so
    // the slowest keystroke is how long typing freezes.
    for (label, query) in [
        ("search_near", "fn new"),
        ("search_far", "fn interaction_fixture"),
        ("search_miss", "zzz_absent_needle_zzz"),
    ] {
        app.type_text("gg");
        paint_diff(&mut app);
        app.type_char('/');
        let mut keystrokes: Vec<_> = query
            .chars()
            .map(|c| frame(&mut app, &mut |app| app.type_char(c)))
            .collect();
        keystrokes.push(frame(&mut app, &mut |app| app.press(KeyCode::Enter)));
        summarize(&format!("{label}_key"), keystrokes);
    }
    app.type_text("gg/self");
    app.press(KeyCode::Enter);
    let samples = (0..100)
        .map(|_| frame(&mut app, &mut |app| app.type_char('n')))
        .collect();
    summarize("search_next", samples);
}

#[test]
fn diff_search_keeps_preview_focus_across_repeated_searches() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 1000);
    let win = preview(&app);
    focus_pane(&mut app, win);
    for _ in 0..2 {
        app.type_text("gg/last change");
        app.press(KeyCode::Enter);
        app.render_silent();
        assert_eq!(app.ui_probe().focus(), Some(win));
        assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 1007);
    }
    app.type_text("gg/9a");
    app.press(KeyCode::Enter);
    let first = app.ui_probe().win(win).unwrap().cursor_abs_row();
    for step in 1..=3 {
        app.type_char('n');
        app.render_silent();
        assert_eq!(
            app.ui_probe().win(win).unwrap().cursor_abs_row(),
            first + step
        );
    }
    app.type_char('N');
    app.render_silent();
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), first + 2);
    assert_eq!(app.ui_probe().focus(), Some(win));
}

#[test]
fn diff_preview_mouse_drag_paints_selection_and_copies() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(160, 32);
    open_fixture(&mut app, 3);
    paint_diff(&mut app);
    let (col, row) = app
        .screen_position("abcdefghij")
        .expect("added row on screen");
    let start = (col + 2, row - 2);
    let end = (col + 10, row);
    app.mouse(MouseEventKind::Down(MouseButton::Left), start);
    app.mouse(MouseEventKind::Drag(MouseButton::Left), end);

    let line = "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789";
    // The block cursor paints over the drag endpoint cell.
    assert_eq!(
        app.highlighted_text("Visual"),
        vec![&line[2..], line, &line[..10]],
        "drag must paint the selected diff text"
    );

    app.mouse(MouseEventKind::Up(MouseButton::Left), end);
    assert_eq!(
        app.tui.clipboard.kill_ring.current().text(),
        format!("{}\n{line}\n{}", &line[2..], &line[..11])
    );
}

/// Shows a diff that lacks the text of its last lines in the focused preview of
/// `app`. Returns the whole diff too, which has it.
fn show_late_diff(app: &mut TestApp) -> [Arc<smelt_transcript::diff::DiffView>; 2] {
    use smelt_buffer::document::RowSource;
    use smelt_transcript::diff::{Diff, DiffView};

    let lines: String = (0..6000)
        .map(|n| format!("+line {n} {}\n", "text ".repeat(12)))
        .collect();
    let patch = format!("diff --git a/a.txt b/a.txt\n@@ -0,0 +1,6001 @@\n{lines}+needle\n");
    let whole = Arc::new(DiffView::new(Arc::new(Diff::parse(patch)), 3));
    let late = Arc::new(DiffView::from_data(whole.to_data().unwrap()));
    let total = late.snapshot().total_rows;
    assert_eq!(late.unread_row(0..total, false), Some(total - 1));
    let win = preview(app);
    app.tui.ui.set_window_document(win, Some(late.clone()));
    app.render_silent();
    [late, whole]
}

/// Gives `late` the text it lacks, and the UI what waited for it.
fn load_late_text(app: &mut TestApp, [late, whole]: &[Arc<smelt_transcript::diff::DiffView>; 2]) {
    let loader = late.loader();
    while app.tui.transcript.seek.is_waiting() {
        let wanted = loader.wanted().unwrap();
        assert!(!wanted.is_empty(), "nothing gets what the UI waits for");
        let text = whole.diff.text(&wanted).unwrap();
        loader.fill(&wanted, &text).unwrap();
        app.tui.dispatch_held_keys(&mut std::io::sink());
    }
    app.render_silent();
}

#[test]
fn search_and_yank_wait_for_diff_text_that_is_not_here() {
    use smelt_edit::{DocPosition, DocRange, RowsCopy};

    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    focus_pane(&mut app, win);

    let views = show_late_diff(&mut app);
    app.type_text("/needle");
    app.press(KeyCode::Enter);
    assert!(app.tui.transcript.seek.is_waiting());
    app.type_text("yy");
    load_late_text(&mut app, &views);
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_abs_row(), 6002);
    assert_eq!(app.transcript_last_copy().as_deref(), Some("needle"));

    let views = show_late_diff(&mut app);
    app.type_text("ggVG");
    assert!(!app.tui.transcript.seek.is_waiting(), "moving never waits");
    app.type_text("y");
    assert!(app.tui.transcript.seek.is_waiting());
    load_late_text(&mut app, &views);
    let copied = app.transcript_last_copy().unwrap();
    let lines: Vec<_> = copied.lines().collect();
    assert_eq!(lines.len(), 6003);
    assert!(lines[6001].starts_with("line 5999 text"), "{}", lines[6001]);
    assert_eq!(lines[6002], "needle");

    let views = show_late_diff(&mut app);
    let at = |row, byte_col| DocPosition { row, byte_col };
    let range = DocRange {
        start: at(6001, 2),
        end: at(6002, 5),
    };
    app.tui.copy_document_rows(win, RowsCopy::selection(range));
    load_late_text(&mut app, &views);
    let copied = app.transcript_last_copy().unwrap();
    assert!(copied.starts_with("line 5999 text"), "{copied}");
    assert!(copied.ends_with("\nnee"), "{copied}");
}

#[test]
fn diff_text_that_cannot_load_ends_what_waits_for_it_without_a_copy() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 100);
    let win = preview(&app);
    focus_pane(&mut app, win);

    let views = show_late_diff(&mut app);
    app.type_text("ggVGy");
    app.press(KeyCode::Esc);
    assert!(!app.tui.transcript.seek.is_waiting());
    let selected = |app: &TestApp| {
        let state = app.ui_probe().win(win).unwrap().document_view_state();
        state.selection_anchor.is_some()
    };
    assert!(!selected(&app));
    app.type_text("ggVGy");
    assert!(app.tui.transcript.seek.is_waiting());
    views[0].loader().fail(false);
    app.tui.dispatch_held_keys(&mut std::io::sink());
    assert!(!app.tui.transcript.seek.is_waiting());
    assert!(!selected(&app));
    assert_eq!(app.transcript_last_copy(), None);
    let notice = app.toast().unwrap().summary;
    assert!(notice.contains("Could not copy the selection"), "{notice}");
    // Asking again gets it once it can load.
    app.type_text("ggVGy");
    load_late_text(&mut app, &views);
    let copied = app.transcript_last_copy().unwrap();
    assert!(copied.ends_with("\nneedle"));
}

/// The session sends a large diff without all its text, which the UI gets from
/// it once a search or a yank needs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_and_yank_reach_the_end_of_a_large_diff_from_the_session() {
    let (dir, _) = committed_repo();
    let lines: String = (0..20_000)
        .map(|n| format!("line {n} {}\n", "text ".repeat(12)))
        .collect();
    std::fs::write(dir.path().join("file.rs"), lines + "needle\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(110, 28);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("line 1 text")
    })
    .await;
    let win = preview(&app);
    focus_pane(&mut app, win);
    app.type_text("ggVGy");
    app.type_text("gg/needle");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| {
        let last = app.ui_probe().win(win).unwrap().cursor_abs_row();
        !app.tui.transcript.seek.is_waiting() && last > 20_000
    })
    .await;
    let copied = app.transcript_last_copy().unwrap();
    assert!(copied.contains("\nline 19999 text"));
    assert!(copied.ends_with("\nneedle"));
}

#[test]
fn native_document_scroll_writes_use_rows_added_since_the_last_paint() {
    use smelt_buffer::document::{DocumentRow, DocumentSnapshot, RowSource};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Growing(AtomicU64);
    impl RowSource for Growing {
        fn snapshot(&self) -> DocumentSnapshot {
            let total_rows = self.0.load(Ordering::Acquire);
            DocumentSnapshot {
                generation: total_rows,
                total_rows,
            }
        }
        fn rows(
            &self,
            range: std::ops::Range<u64>,
            _: &smelt_core::theme::Theme,
        ) -> Vec<DocumentRow> {
            let end = range.end.min(self.0.load(Ordering::Acquire));
            (range.start..end)
                .map(|row| DocumentRow {
                    text: format!("row {row}"),
                    ..Default::default()
                })
                .collect()
        }
    }
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_lua_result(
        r#"
        list = smelt.win.new(smelt.buf.new(), { name = 'doc.list', surface = 'list_inert', kind = 'list' })
        smelt.overlay.new({ name = 'documents', width = 60, height = 12, layout = smelt.ui.leaf(list) })
        "#,
    )
    .unwrap();
    let win = app.ui_probe().named_win("doc.list").unwrap();
    let source = Arc::new(Growing(AtomicU64::new(50)));
    app.tui.ui.set_window_document(win, Some(source.clone()));
    app.run_lua_result("list:set_cursor(50)").unwrap();
    app.render_silent();
    let bottom = app.ui_probe().win(win).unwrap().scroll_top();
    assert!(bottom > 0);
    // Rows arrive above; a scroll written before the next repaint reaches
    // them instead of stopping at the last painted length.
    source.0.store(60, Ordering::Release);
    app.run_lua_result(&format!("list:set_scroll({})", bottom + 11))
        .unwrap();
    app.render_silent();
    assert_eq!(app.ui_probe().win(win).unwrap().scroll_top(), bottom + 10);
}

#[test]
fn diff_header_spans_configured_width_and_standalone_fills_screen() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.run_lua_result("smelt.ui.configure('diff', {width = 80})")
        .unwrap();
    open_fixture(&mut app, 10);
    let frame = app.render_to_frame().text();
    let line = frame.lines().next().unwrap();
    assert!(line.starts_with("          ─ status"), "{frame}");
    assert_eq!(line.trim().chars().count(), 80, "{frame}");

    app.type_char('q');
    assert!(app.run_lua("require('smelt.plugins.diff').open({ standalone = true })"));
    app.drive_lua_tasks();
    let snapshot = app.render_to_frame();
    let frame = snapshot.text();
    assert!(
        snapshot.rows[0].starts_with("─ status  branch  history ─"),
        "{frame}"
    );
    assert!(snapshot.rows[0].ends_with('─'), "{frame}");
    let current_tab_bg = app.ui_probe().theme().get("SmeltRaisedBg").bg;
    assert!(current_tab_bg.is_some());
    assert_eq!(snapshot.styles[0][1].bg, current_tab_bg, "{frame}");
}

#[test]
fn diff_full_screen_esc_quits_only_when_nothing_is_pending() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    open_fixture(&mut app, 10);
    app.type_char('q');
    assert!(app.run_lua("require('smelt.plugins.diff').open({ standalone = true })"));
    app.drive_lua_tasks();
    app.render_silent();

    app.type_char('V');
    app.press(KeyCode::Esc);
    assert!(!diff_closed(&app), "Esc leaves visual mode first");

    app.type_char('X');
    let frame = app.render_to_frame().text();
    assert!(frame.contains("discard changes"), "{frame}");
    app.press(KeyCode::Esc);
    let frame = app.render_to_frame().text();
    assert!(
        !diff_closed(&app) && !frame.contains("discard changes"),
        "{frame}"
    );

    app.press(KeyCode::Esc);
    assert!(diff_closed(&app));
}

#[test]
fn diff_discard_question_ends_when_the_cursor_moves() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    open_fixture(&mut app, 10);
    app.type_char('q');
    assert!(app.run_lua("require('smelt.plugins.diff').open({ standalone = true })"));
    app.drive_lua_tasks();
    app.render_silent();
    assert!(app.run_lua(
        "_G.discarded = 0; smelt.git.discard = function() _G.discarded = _G.discarded + 1; return true end"
    ));
    app.type_char('X');
    assert!(app.render_to_frame().text().contains("discard changes"));
    app.type_char('j');
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("discard changes"), "{frame}");
    app.type_char('y');
    app.drive_lua_tasks();
    assert!(app.run_lua("assert(_G.discarded == 0)"));
}

/// A repository on `main` with one commit, "initial version", and a clean
/// working tree.
fn committed_repo() -> (tempfile::TempDir, impl Fn(&[&str])) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let git = move |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "review tester"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(dir.path().join("file.rs"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "initial version"]);
    (dir, git)
}

/// A repository whose `file.rs` has two changes far enough apart to show as
/// two hunks, with nothing staged.
fn two_hunk_repo() -> (tempfile::TempDir, impl Fn(&[&str]) -> String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let git = move |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    let base: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
    std::fs::write(dir.path().join("file.rs"), base.join("\n") + "\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let mut changed = base.clone();
    changed[1] = "first change".into();
    changed[27] = "second change".into();
    std::fs::write(dir.path().join("file.rs"), changed.join("\n") + "\n").unwrap();
    (dir, git)
}

/// Move the preview cursor to the last row showing `text`.
fn preview_cursor_to(app: &mut TestApp, text: &str) {
    let win = preview(app);
    let Some(source) = app.ui_probe().win(win).unwrap().row_source().cloned() else {
        panic!(
            "the preview shows no patch:\n{}",
            app.render_to_frame().text()
        );
    };
    let rows = source.rows(0..200, app.ui_probe().theme());
    let row = rows
        .iter()
        .rposition(|row| row.text.contains(text))
        .unwrap_or_else(|| panic!("no row shows {text:?}:\n{}", app.render_to_frame().text()));
    app.type_text(&format!("{}G", row + 1));
    paint_diff(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_opens_with_the_file_list_focused() {
    let (dir, _git) = two_hunk_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 1").await;
    assert_eq!(app.ui_probe().focus(), Some(sidebar(&app)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_preview_opens_the_working_tree_at_the_selected_line() {
    let (dir, _git) = two_hunk_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 1").await;
    let win = preview(&app);
    focus_pane(&mut app, win);
    preview_cursor_to(&mut app, "second change");
    app.type_char('o');
    let frame = app.render_to_frame().text();
    assert!(frame.contains("line 15"), "{frame}");
    app.type_char('a');
    let source = app.tui.prompt_buf().source();
    assert!(
        source.contains("file.rs:28") && source.contains("second change"),
        "{source}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_preview_stages_unstages_and_discards_the_hunks_under_cursor_or_selection() {
    let (dir, git) = two_hunk_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 1").await;
    let win = preview(&app);
    focus_pane(&mut app, win);

    preview_cursor_to(&mut app, "first change");
    app.type_char('s');
    wait_for_diff_section(&mut app, "staged 1").await;
    let staged = git(&["diff", "--cached"]);
    assert!(staged.contains("+first change"), "{staged}");
    assert!(!staged.contains("second change"), "{staged}");
    assert!(git(&["diff"]).contains("+second change"));
    assert_eq!(
        app.ui_probe().focus(),
        Some(win),
        "focus stays in the patch"
    );

    // The staged copy of the hunk comes last, in the staged section.
    preview_cursor_to(&mut app, "first change");
    app.type_char('u');
    wait_for_diff_section(&mut app, "staged none").await;
    assert!(git(&["diff", "--cached"]).is_empty());
    assert!(app.render_to_frame().text().contains("nothing staged"));
    let files = sidebar(&app);
    focus_pane(&mut app, files);
    app.type_text("ggj");
    paint_diff(&mut app);
    focus_pane(&mut app, win);

    // A Visual selection over both hunks stages them together, as the whole file.
    preview_cursor_to(&mut app, "first change");
    app.type_char('V');
    preview_cursor_to(&mut app, "second change");
    app.type_char('s');
    wait_for_diff_section(&mut app, "unstaged none").await;
    assert_eq!(app.ui_probe().win(win).unwrap().vim_mode(), VimMode::Normal);
    assert!(git(&["diff"]).is_empty());
    git(&["reset", "-q"]);

    // Discard asks first, then drops only the hunk under the cursor.
    app.type_char('r');
    wait_for_diff_section(&mut app, "unstaged 1").await;
    focus_pane(&mut app, win);
    preview_cursor_to(&mut app, "second change");
    app.type_char('X');
    assert!(app
        .render_to_frame()
        .text()
        .contains("discard changes to the selected hunks?"));
    let file = dir.path().join("file.rs");
    let kept = std::fs::read_to_string(&file)
        .unwrap()
        .replace("second change", "line 28");
    app.type_char('y');
    // Git rewrites the file in steps, so wait for all of it.
    wait_for_diff(&mut app, |_| {
        std::fs::read_to_string(&file).is_ok_and(|worktree| worktree == kept)
    })
    .await;

    // A hunk from a snapshot the index has moved past changes nothing. The
    // reload after the discard finishes first, so the snapshot predates the
    // index change below.
    wait_for_diff(&mut app, |app| {
        let frame = app.render_to_frame().text();
        !frame.contains("discarding") && !frame.contains("refreshing")
    })
    .await;
    git(&["add", "file.rs"]);
    let index = git(&["diff", "--cached"]);
    focus_pane(&mut app, win);
    preview_cursor_to(&mut app, "first change");
    app.type_char('s');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame().text().contains("stage failed")
    })
    .await;
    assert_eq!(git(&["diff", "--cached"]), index);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_hunk_key_between_hunks_says_nothing_changed() {
    let (dir, git) = two_hunk_repo();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 40);
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 1").await;
    let win = preview(&app);
    focus_pane(&mut app, win);
    preview_cursor_to(&mut app, "unchanged lines");
    app.type_char('s');
    wait_for_diff(&mut app, |app| {
        app.render_to_frame()
            .text()
            .contains("stage failed: no changes selected")
    })
    .await;
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("traceback"), "{frame}");
    assert!(git(&["diff", "--cached"]).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_repeated_stage_keys_stage_consecutive_files_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    for name in ["a", "b", "c", "d", "e"] {
        std::fs::write(dir.path().join(format!("{name}.rs")), "new\n").unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(
        r#"
        local index = smelt.git.stage
        index_ranges = {}
        smelt.git.stage = function(diff, sel, action)
            index_ranges[#index_ranges + 1] = sel.files[1] .. "-" .. sel.files[2]
            if #index_ranges == 1 then smelt.sleep(100) end
            return index(diff, sel, action)
        end
    "#,
    )
    .unwrap();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 5").await;
    // Each key acts on the file the previous one moved to, before any of
    // them finished. The keys queued behind the first join into one job.
    app.type_text("ssss");
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("staging · 1 queued"), "{frame}");
    app.settle_lua();
    app.feed_one(SourceEvent::Tick(200));
    app.tick_timers();
    wait_for_diff_section(&mut app, "unstaged 1").await;
    assert_eq!(
        git(&["diff", "--cached", "--name-only"]),
        "a.rs\nb.rs\nc.rs\nd.rs\n"
    );
    app.run_lua_result(
        r#"assert(table.concat(index_ranges, " ") == "1-1 2-4", table.concat(index_ranges, " "))"#,
    )
    .unwrap();
    let window = app.ui_probe().win(preview(&app)).unwrap();
    let row = window.cursor_abs_row();
    let header = &window
        .row_source()
        .unwrap()
        .rows(row..row + 1, app.ui_probe().theme())[0];
    assert!(header.text.contains("e.rs"), "{header:?}");
}

/// The file list shows before the patches do, and its files stage already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_stages_files_whose_patches_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["-c", "user.name=test", "-c", "user.email=test@test"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join("a.rs"), "old\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "first"]);
    std::fs::write(dir.path().join("a.rs"), "new\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "new\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(
        r#"
        local diff = smelt.git.diff
        smelt.git.diff = function(opts)
            while opts.patches ~= false and not load_patches do smelt.sleep(10) end
            return diff(opts)
        end
    "#,
    )
    .unwrap();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    let deadline = smelt_test_support::wait::deadline();
    while !app.render_to_frame().text().contains("unstaged 2") {
        assert!(std::time::Instant::now() < deadline);
        app.feed_one(SourceEvent::LuaWakeup);
        paint_diff(&mut app);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    app.type_text("ss");
    app.run_lua_result("load_patches = true").unwrap();
    app.feed_one(SourceEvent::Tick(20));
    wait_for_diff_section(&mut app, "staged 2").await;
    assert_eq!(git(&["diff", "--cached", "--name-only"]), "a.rs\nb.rs\n");
}

/// A failed change drops the changes queued after it, since they assumed it
/// would succeed, and the header says how many.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_failed_stage_drops_the_changes_queued_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    for name in ["a", "b", "c", "d"] {
        std::fs::write(dir.path().join(format!("{name}.rs")), "new\n").unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(
        r#"
        index_calls = 0
        smelt.git.stage = function()
            index_calls = index_calls + 1
            smelt.sleep(100)
            return nil, "fatal: index.lock exists"
        end
    "#,
    )
    .unwrap();
    app.type_text("/diff");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "unstaged 4").await;
    // `s` on d.rs does not join the queued job for b.rs: c.rs lies between.
    app.type_text("ssjs");
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("staging · 2 queued"), "{frame}");
    // Start the staging job before its sleep's time passes.
    app.settle_lua();
    app.feed_one(SourceEvent::Tick(200));
    app.tick_timers();
    app.settle_lua();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("stage failed, 2 queued dropped: index.lock exists"),
        "{frame}"
    );
    assert_eq!(
        app.lua_probe()
            .lua
            .globals()
            .get::<usize>("index_calls")
            .unwrap(),
        1
    );
    assert_eq!(git(&["diff", "--cached", "--name-only"]), "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_q_closes_the_viewer_and_quits_a_standalone_run() {
    let (dir, _git) = two_hunk_repo();
    for standalone in [false, true] {
        let builder = TestApp::builder().with_cwd(dir.path());
        let mut app = if standalone {
            builder.with_cli_command("diff", &[]).build()
        } else {
            builder.build()
        };
        app.set_terminal_size(110, 20);
        if !standalone {
            assert!(app.run_lua("require('smelt.plugins.diff').open()"));
        }
        wait_for_diff_section(&mut app, "unstaged 1").await;
        app.type_char('q');
        app.drive_lua_tasks();
        app.settle_frame();
        assert!(diff_closed(&app), "standalone = {standalone}");
        assert_eq!(app.tui.quit_is_pending(), standalone);
        assert_eq!(app.tui.exit_status().map(|exit| exit.code), None);
    }
}

/// `c` and `C` run `git commit` and `git commit --amend` over the viewer, with
/// Git's own editor and hooks. The page goes away with a commit and stays with
/// a failure, and the header reports either.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_commit_opens_the_git_editor_and_stays_open_to_show_a_failed_hook() {
    let (dir, git) = two_hunk_repo();
    git(&["add", "."]);
    let editor = "f() { printf 'subject: '; read -r subject; echo \"$subject\" > \"$1\"; }; f";
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(110, 20);
    assert!(app.run_lua(&format!(
        "smelt.os.setenv('GIT_EDITOR', [[{editor}]]); smelt.cmd.run('diff')"
    )));
    wait_for_diff_section(&mut app, "staged 1").await;
    let shows = |app: &mut TestApp, text: &str| app.render_to_frame().text().contains(text);

    app.type_char('c');
    wait_for_diff(&mut app, |app| shows(app, "subject:")).await;
    app.type_text("from editor");
    app.press(KeyCode::Enter);
    wait_for_diff_section(&mut app, "staged none").await;
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("subject:"), "{frame}");
    assert!(frame.contains("from editor"), "{frame}");
    assert_eq!(git(&["log", "-1", "--format=%s"]), "from editor\n");

    let hook = dir.path().join(".git/hooks/commit-msg");
    std::fs::write(&hook, "#!/bin/sh\necho 'the hook says no' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    app.type_char('C');
    wait_for_diff(&mut app, |app| shows(app, "subject:")).await;
    app.type_text("amended");
    app.press(KeyCode::Enter);
    wait_for_diff(&mut app, |app| shows(app, "exit 1")).await;
    assert!(shows(&mut app, "the hook says no"));
    app.press(KeyCode::Esc);
    wait_for_diff(&mut app, |app| shows(app, "amend failed")).await;
    assert!(!diff_closed(&app));
    assert_eq!(git(&["log", "-1", "--format=%s"]), "from editor\n");
}

#[test]
fn diff_preview_pan_stops_at_row_end_and_each_file_starts_at_left_edge() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    open_fixture(&mut app, 3);
    let win = preview(&app);
    focus_pane(&mut app, win);
    let left = |app: &TestApp| app.ui_probe().win(win).unwrap().scroll_left;
    for _ in 0..20 {
        app.type_char('L');
        app.render_silent();
    }
    let end = left(&app);
    assert!(end > 4, "the patch rows are wider than the pane");
    app.type_char('L');
    app.render_silent();
    assert_eq!(left(&app), end);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("uvwxyz0123456789"),
        "row ends stay in view:\n{frame}"
    );
    app.type_char('H');
    app.render_silent();
    assert_eq!(left(&app), end - 4);
    app.press_mod(KeyCode::Char('j'), KeyModifiers::CONTROL);
    paint_diff(&mut app);
    assert_eq!(left(&app), 0);
    assert!(app.render_to_frame().text().contains("last change"));
}

#[test]
fn diff_refresh_updates_the_preview_with_a_folder_selected() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 28);
    app.run_lua_result(
        r#"
        local function patch(path, text)
            return ('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+%s\n'):format(path, path, text)
        end
        local diff_patch = patch('src/old.rs', 'old patch')
        smelt.git.diff = function() return { diff = smelt.diff.parse(diff_patch) } end
        smelt.cmd.run('diff')
        function replace_patch() diff_patch = patch('src/new.rs', 'new patch') end
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let files = sidebar(&app);
    app.type_char('k');
    paint_diff(&mut app);
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 1);
    assert!(app.render_to_frame().text().contains("old patch"));

    app.run_lua_result("replace_patch()").unwrap();
    app.type_char('r');
    app.drive_lua_tasks();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert_eq!(app.ui_probe().win(files).unwrap().cursor_abs_row(), 1);
    assert!(frame.contains("new patch"), "{frame}");
    assert!(!frame.contains("old.rs"), "{frame}");
}

#[test]
fn diff_history_enter_opens_the_commit_under_the_cursor() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(
        r#"
        local commits = {}
        for i = 1, 2 do
            commits[i] = { id = string.rep(tostring(i), 40), subject = 'commit ' .. i,
                author = 'a', age = 'now', message = 'commit ' .. i }
        end
        local loaded = false
        smelt.git.history = function()
            if loaded then smelt.sleep(100) end
            loaded = true
            return { commits = commits, head = commits[1].id }
        end
        smelt.git.stats = function() return {} end
        local function patch(path, text)
            return ('diff --git a/%s b/%s\n@@ -0,0 +1 @@\n+%s\n'):format(path, path, text)
        end
        smelt.git.diff = function(o)
            local n = o.revision and o.revision:sub(1, 1) or 'w'
            local text = patch('file' .. n .. '.rs', 'patch ' .. n)
            if n == '2' then
                smelt.sleep(100)
                if fail_preview then return nil, 'failed commit 2' end
                text = text .. patch('other.rs', 'another file')
            end
            return { diff = smelt.diff.parse(text) }
        end
        smelt.cmd.run('diff', {'--history'})
    "#,
    )
    .unwrap();
    app.settle_lua();
    paint_diff(&mut app);
    let before = app.render_to_frame().text();
    assert!(before.contains("patch 1"), "{before}");

    // Both keys can arrive in one terminal batch, before cursor_moved runs.
    // A result arriving after we move back must neither open the old entry
    // nor replace the current preview with the old entry's error.
    for fail in [true, false] {
        app.run_lua_result(&format!("fail_preview = {fail}"))
            .unwrap();
        app.feed_batch([
            key_press(KeyCode::Char('j'), KeyModifiers::NONE),
            key_press(KeyCode::Enter, KeyModifiers::NONE),
        ]);
        app.settle_lua();
        app.type_char('k');
        app.feed_one(SourceEvent::Tick(200));
        app.tick_timers();
        app.settle_lua();
        paint_diff(&mut app);
        app.settle_lua();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("1111111 commit 1"), "{frame}");
        assert!(frame.contains("patch 1"), "{frame}");
    }

    app.type_char('j');
    app.press(KeyCode::Enter);
    app.settle_lua();
    app.feed_one(SourceEvent::Tick(400));
    app.tick_timers();
    app.settle_lua();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("patch 2"), "{frame}");
    assert!(frame.contains("22222222 · first parent"), "{frame}");
    assert!(!frame.contains("1111111 commit 1"), "{frame}");

    // The old file tree remains active until the refreshed commit list arrives.
    app.type_char('r');
    app.settle_lua();
    app.type_char('j');
    paint_diff(&mut app);
    let win = app.ui_probe().win(preview(&app)).unwrap();
    let row = win.cursor_abs_row();
    let header = &win
        .row_source()
        .unwrap()
        .rows(row..row + 1, app.ui_probe().theme())[0];
    assert!(header.text.contains("other.rs"), "{header:?}");

    app.feed_one(SourceEvent::Tick(200));
    app.tick_timers();
    app.settle_lua();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("1111111 commit 1"), "{frame}");
}

#[test]
fn diff_list_move_while_totals_load_shows_the_new_commit() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(r#"
        local commits = {}
        for i = 1, 5 do
            commits[i] = { id = string.rep(tostring(i), 40), subject = 'commit ' .. i,
                author = 'a', age = 'now', message = 'commit ' .. i }
        end
        smelt.git.history = function() return { commits = commits, head = commits[1].id, more = false } end
        smelt.git.stats = function(o)
            smelt.sleep(100)
            local out = {}
            for _, id in ipairs(o.commits) do out[id] = { additions = 1, deletions = 0 } end
            return out
        end
        smelt.git.diff = function(o)
            local n = o.revision and o.revision:sub(1, 1) or 'w'
            local path = 'file' .. n .. '.rs'
            return { diff = smelt.diff.parse('diff --git a/' .. path .. ' b/' .. path .. '\n@@ -0,0 +1 @@\n+x\n') }
        end
        smelt.cmd.run('diff', {'--history'})
    "#).unwrap();
    app.settle_lua();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("file1.rs"), "{frame}");
    // The totals redraw the list after `j` moves the cursor and before its
    // cursor event dispatches.
    app.type_char('j');
    app.feed_one(SourceEvent::Tick(200));
    app.tick_timers();
    app.settle_lua();
    paint_diff(&mut app);
    app.settle_lua();
    paint_diff(&mut app);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("2222222 commit 2 +1"),
        "totals arrived:\n{frame}"
    );
    assert!(
        frame.contains("file2.rs"),
        "the moved-to commit shows:\n{frame}"
    );
    assert!(frame.contains("22222222 · first parent"), "{frame}");
}
