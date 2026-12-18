use crate::app::TuiApp;
use crate::commands::{ExecEvent, ShellSink};
use smelt_core::signals::ShellEvent;

impl TuiApp {
    pub(crate) fn publish_shell_start(&mut self, command: &str) {
        let id = self.overlays.next_shell_id();
        self.publish_shell(ShellEvent::Start {
            id,
            command: command.to_owned(),
        });
    }

    fn publish_shell(&mut self, event: ShellEvent) {
        self.core.signals.emit_dyn("shell", std::rc::Rc::new(event));
        self.request_continuation_render();
    }

    pub(super) fn dispatch_shell_event(&mut self, event: ExecEvent) {
        let Some(sink) = self.overlays.execution_sink() else {
            return;
        };
        let id = self.overlays.shell_id();
        if matches!(event, ExecEvent::Done { .. }) {
            self.overlays.finish_execution();
        }
        match (sink, event) {
            (ShellSink::Transcript, ExecEvent::Output(line)) => self.append_exec_output(line),
            (ShellSink::Transcript, ExecEvent::Done { output, .. }) => {
                self.finish_exec(Some(output))
            }
            (ShellSink::Command, ExecEvent::Output(text)) => {
                self.publish_shell(ShellEvent::Output { id, text })
            }
            (
                ShellSink::Command,
                ExecEvent::Done {
                    output,
                    exit_code,
                    termination,
                },
            ) => self.publish_shell(ShellEvent::Exit {
                id,
                text: output,
                exit_code,
                termination,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::app::test_harness::TestApp;
    use crossterm::event::KeyCode;

    fn start(app: &mut TestApp) -> tokio_util::sync::CancellationToken {
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        let kill = tokio_util::sync::CancellationToken::new();
        app.tui.publish_shell_start("echo hello");
        app.tui
            .overlays
            .install_execution(crate::commands::ExecHandle {
                rx,
                kill: kill.clone(),
                sink: ShellSink::Command,
            });
        app.render_silent();
        kill
    }

    fn lines(app: &TuiApp) -> &[String] {
        let win = app.ui.named_win("smelt.shell").expect("shell panel opens");
        assert_eq!(app.ui.focus(), Some(win));
        app.ui.buf(app.ui.win(win).unwrap().buf).unwrap().lines()
    }

    #[test]
    fn shell_panel_open_output_finish_and_close_lifecycle() {
        let mut app = TestApp::builder().build();
        start(&mut app);
        app.tui
            .dispatch_shell_event(ExecEvent::Output("live preview".into()));
        app.render_silent();
        assert_eq!(lines(&app.tui), ["live preview"]);
        app.tui.dispatch_shell_event(ExecEvent::Done {
            output: "hello\nworld".into(),
            exit_code: Some(3),
            termination: Some(protocol::JobTermination::Exited),
        });
        app.render_silent();
        assert_eq!(lines(&app.tui), ["hello", "world", "", "[exit 3]"]);
        app.press(KeyCode::Char('q'));
        assert!(app.ui_probe().named_win("smelt.shell").is_none());
        assert!(app.ui_probe().focused_overlay().is_none());
    }

    #[test]
    fn shell_panel_reattaches_to_live_output_on_reload() {
        let mut app = TestApp::builder().build();
        let kill = start(&mut app);
        app.tui
            .dispatch_shell_event(ExecEvent::Output("before".into()));
        app.render_silent();
        app.reload_lua();
        app.tui
            .dispatch_shell_event(ExecEvent::Output("after".into()));
        app.render_silent();
        assert!(!kill.is_cancelled());
        assert_eq!(lines(&app.tui), ["before", "after"]);
        app.tui.dispatch_shell_event(ExecEvent::Done {
            output: "finished".into(),
            exit_code: Some(0),
            termination: Some(protocol::JobTermination::Exited),
        });
        app.render_silent();
        assert_eq!(lines(&app.tui), ["finished", "", "[exit 0]"]);
        app.reload_lua();
        assert!(app.ui_probe().named_win("smelt.shell").is_none());
    }

    #[test]
    fn shell_panel_follows_workspace_when_status_moves() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.set_terminal_size(100, 30);
        start(&mut app);
        app.run_lua_result(
            r#"
            local ui = smelt.ui
            ui.source('screen', 'root', function(ctx)
                local p = ctx.parts
                return ui.vbox({
                    { p.statusline, height = 2 },
                    { ui.frame(p.body, { padding = 2 }), height = 'fill' },
                })
            end)
        "#,
        )
        .unwrap();
        app.render_silent();
        let panel = app.tui.ui.focused_overlay().unwrap();
        let rect = app.tui.ui.resolved_overlay_rect(panel).unwrap();
        assert_eq!((rect.x, rect.width, rect.bottom()), (2, 96, 28));
    }

    #[test]
    fn shell_panel_displays_typed_termination_status() {
        let mut app = TestApp::builder().build();
        start(&mut app);
        app.tui.dispatch_shell_event(ExecEvent::Done {
            output: "partial output".into(),
            exit_code: None,
            termination: Some(protocol::JobTermination::OutOfMemory),
        });
        app.render_silent();
        assert_eq!(lines(&app.tui), ["partial output", "", "[out of memory]"]);
    }

    #[test]
    fn closing_shell_panel_cancels_only_its_own_job() {
        let mut app = TestApp::builder().build();
        let kill = start(&mut app);
        let first = app.tui.overlays.shell_id();
        app.press(KeyCode::Esc);
        app.settle_lua();
        assert!(kill.is_cancelled());
        assert!(!app.tui.overlays.cancel_shell(first));
        app.tui.dispatch_shell_event(ExecEvent::Done {
            output: String::new(),
            exit_code: None,
            termination: Some(protocol::JobTermination::Stopped),
        });
        assert!(!app.tui.overlays.execution_is_running());
        let next = start(&mut app);
        assert!(!app.tui.overlays.cancel_shell(first));
        assert!(!next.is_cancelled());
        assert!(app.tui.close_focused_context());
        app.settle_lua();
        assert!(next.is_cancelled());
    }

    #[test]
    fn ctrl_c_keeps_shell_output_until_the_supervisor_reports_termination() {
        let mut app = TestApp::builder().build();
        let kill = start(&mut app);
        app.press_mod(KeyCode::Char('c'), crossterm::event::KeyModifiers::CONTROL);
        assert!(kill.is_cancelled());
        app.tui.dispatch_shell_event(ExecEvent::Done {
            output: "partial".into(),
            exit_code: None,
            termination: Some(protocol::JobTermination::Stopped),
        });
        app.render_silent();
        assert_eq!(lines(&app.tui), ["partial", "", "[stopped]"]);
    }

    #[test]
    fn plugin_can_replace_shell_output_and_stop_its_job() {
        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            smelt.cmd.shell_panel:remove()
            smelt.events.on('shell', function(e)
                if e.kind == 'start' then
                    seen = e.command
                    smelt.cmd.cancel_shell(e.id)
                end
            end)
        "#,
        )
        .unwrap();
        let kill = start(&mut app);
        assert!(kill.is_cancelled());
        assert_eq!(app.eval_lua::<String>("return seen").unwrap(), "echo hello");
        assert!(app.ui_probe().active_modal().is_none());
    }

    async fn finish(app: &mut TuiApp) {
        while app.overlays.execution_is_running() {
            let event =
                tokio::time::timeout(Duration::from_secs(5), app.overlays.next_execution_event())
                    .await
                    .expect("shell command completes")
                    .expect("terminal event");
            app.dispatch_shell_event(event);
            app.drain_signals_pending();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_shell_panel_streams_stdout_stderr_and_exit_status() {
        let mut test_app = crate::app::test_harness::TestApp::builder().build();
        let app = &mut test_app.tui;
        let handle = app
            .start_shell_escape_with_sink(
                "printf 'stdout-line\\n'; printf 'stderr-line\\n' >&2; exit 7",
                ShellSink::Command,
            )
            .expect("shell command starts");
        app.overlays.install_execution(handle);

        finish(app).await;
        let lines = lines(app);
        assert!(lines.iter().any(|line| line == "stdout-line"));
        assert!(lines.iter().any(|line| line == "stderr-line"));
        assert_eq!(lines.last().map(String::as_str), Some("[exit 7]"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_shell_transcript_replaces_live_preview_with_final_output() {
        let mut test_app = crate::app::test_harness::TestApp::builder().build();
        let app = &mut test_app.tui;
        let handle = app
            .start_shell_escape(
                "i=1; while [ $i -le 300 ]; do printf 'line-%03d\\n' $i; i=$((i + 1)); done",
            )
            .expect("shell command starts");
        app.overlays.install_execution(handle);

        finish(app).await;

        assert!(app.render_pending_transient_frame_to(&mut std::io::sink()));
        let history = app.conversation.transcript().history();
        let block = history
            .last_transcript_block_id()
            .and_then(|id| history.block(id))
            .expect("completed exec block");
        let smelt_transcript::transcript_model::Block::Exec { output, .. } = block else {
            panic!("last block is exec output");
        };
        let output = output.snapshot();
        assert!(output.contains("line-001"));
        assert!(output.contains("line-300"));
        assert!(!output.contains("live process output truncated"));
    }

    #[test]
    fn shell_panel_enforces_the_retained_line_cap() {
        let mut app = TestApp::builder().build();
        start(&mut app);
        let text = (0..10017)
            .map(|index| format!("line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.tui.dispatch_shell_event(ExecEvent::Output(text));
        app.render_silent();
        let lines = lines(&app.tui);
        assert_eq!(lines.len(), 10000);
        assert_eq!(lines.first().map(String::as_str), Some("line-17"));
        assert_eq!(lines.last().map(String::as_str), Some("line-10016"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_real_shell_command_kills_and_reaps_its_process_group() {
        let mut test_app = crate::app::test_harness::TestApp::builder().build();
        let app = &mut test_app.tui;
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("shell.pid");
        let command = format!("echo $$ > '{}'; sleep 30 & wait", pid_file.display());
        let mut handle = app
            .start_shell_escape_with_sink(&command, ShellSink::Command)
            .expect("shell command starts");

        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = text.trim().parse::<i32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "shell did not write its pid: {:?}",
                std::fs::read_to_string(&pid_file)
            )
        });
        handle.kill.cancel();

        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match handle.rx.recv().await {
                    Some(crate::commands::ExecEvent::Done {
                        exit_code,
                        termination,
                        ..
                    }) => break (exit_code, termination),
                    Some(crate::commands::ExecEvent::Output(_)) => {}
                    None => panic!("shell event channel closed before completion"),
                }
            }
        })
        .await
        .expect("cancelled shell is reaped");
        assert_eq!(done, (None, Some(protocol::JobTermination::Stopped)));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
