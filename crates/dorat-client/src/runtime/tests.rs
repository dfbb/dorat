use super::*;
use crate::ActiveModal;
use std::sync::atomic::AtomicUsize;

fn make_test_runtime() -> (
    ClientRuntime,
    mpsc::UnboundedReceiver<WireFrame>,
    Arc<AtomicUsize>,
) {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    view.viewed_tab_id = Some("tab-1".to_string());
    let dirty_gen = AtomicU64::new(view.dirty_gen());
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let shared = Arc::new(RuntimeShared {
        view: Mutex::new(view),
        dirty_gen,
        is_remote: AtomicBool::new(false),
        actions: Mutex::new(Vec::new()),
        shutting_down_server: AtomicBool::new(false),
        rtt_poll_notify: Notify::new(),
        waker: Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    });
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (attachment_tx, _attachment_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let rt = ClientRuntime {
        shared,
        config_path: PathBuf::from("/tmp/dorat-test-config.toml"),
        state_dir: PathBuf::from("/tmp/dorat-test-state"),
        attachment_dir_override: Arc::new(Mutex::new(None)),
        outbound_tx,
        cmd_tx,
        attachment_tx,
        shutdown_tx,
        thread: Mutex::new(None),
    };
    (rt, outbound_rx, wakes)
}

#[test]
fn runtime_commands_route_through_run_view_mutation() {
    let (rt, mut outbound_rx, wakes) = make_test_runtime();

    // ResetTerminal command emits ResetTerminal, marks dirty, pushes Redraw, and wakes.
    let gen_before = rt.dirty_gen();
    rt.execute(WindowCommand::ResetTerminal);
    let frame = outbound_rx.try_recv().expect("ResetTerminal frame");
    assert!(matches!(
        frame.parse_client_control(),
        Ok(Some(ClientControl::ResetTerminal { ref tab_id })) if tab_id == "tab-1"
    ));
    assert!(
        rt.dirty_gen() > gen_before,
        "execute(WindowCommand::ResetTerminal) must mark view dirty"
    );
    let actions = rt.poll_actions();
    assert!(
        actions.iter().any(|a| matches!(a, ClientAction::Redraw)),
        "execute(WindowCommand::ResetTerminal) must enqueue ClientAction::Redraw"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 1);

    // OpenSettings emits QueryServerStatus via eff.outbound, opens modal, redraws, wakes.
    wakes.store(0, Ordering::SeqCst);
    rt.execute(WindowCommand::OpenSettings(None));
    let frame = outbound_rx.try_recv().expect("QueryServerStatus frame");
    assert!(matches!(
        frame.parse_client_control(),
        Ok(Some(ClientControl::QueryServerStatus))
    ));
    assert!(rt.shared.view.lock().unwrap().overlays.modal().is_open());
    assert!(rt.poll_actions().iter().any(|a| matches!(a, ClientAction::Redraw)));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);

    // QuitGui and QuitStopServer route through execute.
    rt.execute(WindowCommand::QuitGui);
    assert!(matches!(
        *rt.shared.view.lock().unwrap().overlays.modal(),
        ActiveModal::ConfirmQuit { .. }
    ));
    rt.execute(WindowCommand::QuitStopServer);
    assert!(matches!(
        *rt.shared.view.lock().unwrap().overlays.modal(),
        ActiveModal::ConfirmQuitStopServer
    ));
    // Remote QuitStopServer flows through WindowCommand::QuitStopServer -> QuitGuiOnly.
    {
        let mut view = rt.shared.view.lock().unwrap();
        view.is_remote = true;
    }
    let _ = rt.poll_actions();
    rt.execute(WindowCommand::QuitStopServer);
    assert!(
        rt.poll_actions()
            .iter()
            .any(|a| matches!(a, ClientAction::QuitGuiOnly)),
        "WindowCommand::QuitStopServer must emit QuitGuiOnly for remote sessions"
    );
}

#[test]
fn c4_direct_send_mutations_route_through_run_view_mutation_without_redraw() {
    let (rt, mut outbound_rx, wakes) = make_test_runtime();
    let gen_before = rt.dirty_gen();

    rt.rename_tab("tab-1", Some("  Build  ".to_string()));
    let f1 = outbound_rx.try_recv().expect("RenameTab frame");
    assert!(matches!(
        f1.parse_client_control(),
        Ok(Some(ClientControl::RenameTab { ref tab_id, ref custom_title }))
            if tab_id == "tab-1" && custom_title.as_deref() == Some("Build")
    ));

    rt.execute(WindowCommand::RenameTab {
        tab_id: "tab-1".to_string(),
        custom_title: Some("  Direct  ".to_string()),
    });
    let f1b = outbound_rx.try_recv().expect("WindowCommand::RenameTab frame");
    assert!(matches!(
        f1b.parse_client_control(),
        Ok(Some(ClientControl::RenameTab { ref tab_id, ref custom_title }))
            if tab_id == "tab-1" && custom_title.as_deref() == Some("Direct")
    ));

    rt.rename_tab("tab-1", Some("   ".to_string()));
    let f2 = outbound_rx.try_recv().expect("RenameTab empty frame");
    assert!(matches!(
        f2.parse_client_control(),
        Ok(Some(ClientControl::RenameTab { ref tab_id, custom_title: None }))
            if tab_id == "tab-1"
    ));

    rt.move_tab_to_workspace("tab-1".to_string(), "ws-2".to_string());
    let f3 = outbound_rx.try_recv().expect("MoveTabToWorkspace frame");
    assert!(matches!(
        f3.parse_client_control(),
        Ok(Some(ClientControl::MoveTabToWorkspace { ref tab_id, ref target_workspace_id }))
            if tab_id == "tab-1" && target_workspace_id == "ws-2"
    ));

    rt.rename_workspace("ws-1", Some("  Dev  ".to_string()));
    let f4 = outbound_rx.try_recv().expect("UpdateWorkspace frame");
    assert!(matches!(
        f4.parse_client_control(),
        Ok(Some(ClientControl::UpdateWorkspace {
            ref workspace_id,
            name: Some(Some(ref n)),
            color: None,
            icon: None,
        })) if workspace_id == "ws-1" && n == "Dev"
    ));

    rt.create_workspace(Some("Agent".to_string()));
    let f5 = outbound_rx.try_recv().expect("CreateWorkspace frame");
    assert!(matches!(
        f5.parse_client_control(),
        Ok(Some(ClientControl::CreateWorkspace {
            name: Some(ref n),
            ref color,
            ..
        })) if n == "Agent" && color == "#89b4fa"
    ));

    assert_eq!(rt.dirty_gen(), gen_before);
    assert!(rt.poll_actions().is_empty());
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    // request_shutdown_server sets shutting_down_server and emits ShutdownServer locally...
    rt.request_shutdown_server();
    assert!(rt.shared.shutting_down_server.load(Ordering::SeqCst));
    let f6 = outbound_rx.try_recv().expect("ShutdownServer frame");
    assert!(matches!(
        f6.parse_client_control(),
        Ok(Some(ClientControl::ShutdownServer))
    ));
    assert_eq!(rt.dirty_gen(), gen_before);
    assert!(rt.poll_actions().is_empty());
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    // ...and is a no-op when remote.
    let (remote_rt, mut remote_rx, remote_wakes) = make_test_runtime();
    remote_rt.shared.is_remote.store(true, Ordering::SeqCst);
    remote_rt.request_shutdown_server();
    assert!(!remote_rt.shared.shutting_down_server.load(Ordering::SeqCst));
    assert!(remote_rx.try_recv().is_err());
    assert!(remote_rt.poll_actions().is_empty());
    assert_eq!(remote_wakes.load(Ordering::SeqCst), 0);
}
