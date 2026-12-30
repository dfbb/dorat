use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use dorat_client::{
    ClientRuntime, ClipboardPayload, Endpoint, KeyDownInput, PlatformChrome, ViewEffects,
    WindowCommand, WindowSessionView, coalesce_outbound_frames, partition_outbound_for_send,
};
use dorat_core::attachment::{MAX_ATTACHMENT_BYTES, encode_rgba_to_png};
use dorat_core::config::Config;
use dorat_core::i18n::{Language, LanguagePreference};
use dorat_core::protocol::{
    ClientKind, PROTOCOL_VERSION, ServerControl, WireFrame, decode_frame, encode_frame,
};
use dorat_core::security::normalize_remote_host;
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabMeta, Workspace};
use dorat_vt::vt_build_id;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::Message;

fn make_tab(id: &str, ws_id: &str, title: &str) -> TabMeta {
    TabMeta {
        id: id.to_string(),
        workspace_id: ws_id.to_string(),
        title: title.to_string(),
        initial_title: None,
        custom_title: None,
        cwd: None,
        shell: None,
        exit_state: TabExitState::Running,
        attention: false,
        agent_status: TabAgentStatus::None,
        runtime_status: Default::default(),
        cols: 80,
        rows: 25,
    }
}

fn make_workspace(id: &str, name: Option<&str>, tabs: &[&str]) -> Workspace {
    Workspace {
        id: id.to_string(),
        name: name.map(str::to_string),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: tabs.iter().map(|s| (*s).to_string()).collect(),
        last_active_tab_id: tabs.first().map(|s| (*s).to_string()),
    }
}

fn sample_png_bytes() -> Vec<u8> {
    let rgba = [255u8, 0, 128, 255, 0, 255, 128, 255];
    encode_rgba_to_png(2, 1, &rgba).expect("valid 2x1 PNG")
}

/// Constructs a valid 2x1 32bpp BI_RGB top-down Win32 DIB buffer (`BITMAPINFOHEADER` + BGRA pixels).
fn sample_dib_bytes() -> Vec<u8> {
    let mut dib = Vec::with_capacity(40 + 8);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&2i32.to_le_bytes()); // biWidth
    dib.extend_from_slice(&(-1i32).to_le_bytes()); // biHeight (top-down)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&8u32.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    // 2 BGRA pixels
    dib.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
    dib
}

type PtyInputLog = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;
type UploadLog = Arc<std::sync::Mutex<Vec<(u64, String, String, Vec<u8>)>>>;

struct AttachmentTestHarness {
    runtime: ClientRuntime,
    pty_inputs: PtyInputLog,
    uploads: UploadLog,
    disconnect_count: Arc<AtomicUsize>,
    tmp_dir: PathBuf,
    paste_dir: PathBuf,
    server_thread: Option<std::thread::JoinHandle<()>>,
}

impl AttachmentTestHarness {
    fn spawn(
        tag: &str,
        is_local: bool,
        max_attachment_bytes: Option<usize>,
        reverse_upload_replies: bool,
        fail_uploads: bool,
    ) -> Self {
        let tmp_dir = std::env::temp_dir().join(format!(
            "dorat-attach-client-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let paste_dir = tmp_dir.join("paste");
        std::fs::create_dir_all(&paste_dir).unwrap();
        let config_path = tmp_dir.join("config.toml");
        std::fs::write(&config_path, "language = \"en\"\n").unwrap();

        let server_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = server_rt.block_on(async {
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()
        });
        let addr = listener.local_addr().unwrap();

        let pty_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let uploads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let disconnect_count = Arc::new(AtomicUsize::new(0));
        let pty_clone = Arc::clone(&pty_inputs);
        let up_clone = Arc::clone(&uploads);
        let disc_clone = Arc::clone(&disconnect_count);
        let tag_owned = tag.to_string();

        let server_thread = std::thread::spawn(move || {
            server_rt.block_on(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let _ = ws.next().await; // Hello

                let welcome = WireFrame::server_control(&ServerControl::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    vt_build_id: vt_build_id().to_string(),
                    server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                    server_pid: 4242,
                    server_instance_id: format!("inst-{tag_owned}"),
                    resize_pull_scrollback: true,
                    scrollback_max_bytes: 8 * 1024 * 1024,
                    continuation_max_bytes: 65536,
                    is_local,
                    conpty_fallback: false,
                    client_id: 1,
                    search_url_template: Some(
                        "https://www.google.com/search?q={query}".to_string(),
                    ),
                    auto_attached_tab_id: None,
                    server_os: Some("linux".to_string()),
                    max_attachment_bytes,
                    theme: None,
                    host_config: None,
                })
                .unwrap();
                let _ = ws.send(Message::Binary(encode_frame(&welcome))).await;

                let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
                    workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
                    tabs: vec![make_tab("t1", "ws1", "shell"), make_tab("t2", "ws1", "other")],
                    tab_sizes: BTreeMap::new(),
                    active_workspace_id: Some("ws1".to_string()),
                    closed_tab_count: 0,
                })
                .unwrap();
                let _ = ws.send(Message::Binary(encode_frame(&snap))).await;

                let sync = WireFrame::FormatterSync {
                    tab_id: "t1".to_string(),
                    sync_id: 1,
                    seq: 1,
                    cols: 80,
                    rows: 25,
                    data: Bytes::from_static(b"ready"),
                };
                let _ = ws.send(Message::Binary(encode_frame(&sync))).await;

                let mut buffered_uploads: Vec<(u64, String, String)> = Vec::new();
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Binary(data) = msg else {
                        continue;
                    };
                    let Ok(frame) = decode_frame(&data) else {
                        continue;
                    };
                    match frame {
                        WireFrame::PtyInput { tab_id, data } => {
                            pty_clone.lock().unwrap().push((tab_id, data.to_vec()));
                        }
                        WireFrame::AttachmentUpload {
                            request_id,
                            tab_id,
                            filename_hint,
                            data,
                        } => {
                            up_clone.lock().unwrap().push((
                                request_id,
                                tab_id.clone(),
                                filename_hint.clone(),
                                data.to_vec(),
                            ));
                            if fail_uploads {
                                let err = WireFrame::server_control(
                                    &ServerControl::AttachmentUploadFailed {
                                        request_id,
                                        tab_id,
                                        code: "storage_error".to_string(),
                                        message: "disk full".to_string(),
                                    },
                                )
                                .unwrap();
                                let _ = ws.send(Message::Binary(encode_frame(&err))).await;
                            } else if reverse_upload_replies {
                                buffered_uploads.push((request_id, tab_id, filename_hint));
                                if buffered_uploads.len() == 2 {
                                    // Reply in reverse order (req 2 BEFORE req 1)!
                                    for (rid, tid, hint) in buffered_uploads.drain(..).rev() {
                                        let rpath = format!("/tmp/dorat-paste/{hint}");
                                        let ok = WireFrame::server_control(
                                            &ServerControl::AttachmentUploaded {
                                                request_id: rid,
                                                tab_id: tid,
                                                remote_path: rpath.clone(),
                                                escaped_path: format!("'{rpath}'"),
                                            },
                                        )
                                        .unwrap();
                                        let _ = ws.send(Message::Binary(encode_frame(&ok))).await;
                                    }
                                }
                            } else {
                                let rpath = format!("/tmp/dorat-paste/{filename_hint}");
                                let ok = WireFrame::server_control(
                                    &ServerControl::AttachmentUploaded {
                                        request_id,
                                        tab_id,
                                        remote_path: rpath.clone(),
                                        escaped_path: format!("'{rpath}'"),
                                    },
                                )
                                .unwrap();
                                let _ = ws.send(Message::Binary(encode_frame(&ok))).await;
                            }
                        }
                        _ => {}
                    }
                }
                disc_clone.fetch_add(1, Ordering::SeqCst);
            });
        });

        let url = normalize_remote_host(&format!("127.0.0.1:{}", addr.port()), false).unwrap();
        let cfg = Config {
            language: LanguagePreference::Fixed(Language::En),
            ..Config::default()
        };
        let client_kind = if is_local {
            ClientKind::LocalDesktop
        } else {
            ClientKind::RemoteDesktop
        };
        let runtime = ClientRuntime::spawn(
            Endpoint::Remote {
                url,
                password: String::new(),
            },
            client_kind,
            config_path,
            cfg,
            Arc::new(|| {}),
        )
        .unwrap();
        runtime.set_attachment_dir_override(Some(paste_dir.clone()));

        for _ in 0..100 {
            if runtime.is_connected() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(runtime.is_connected(), "harness did not connect");
        // Wait for FormatterSync replica to be ready.
        std::thread::sleep(Duration::from_millis(80));

        Self {
            runtime,
            pty_inputs,
            uploads,
            disconnect_count,
            tmp_dir,
            paste_dir,
            server_thread: Some(server_thread),
        }
    }

    fn wait_for_pty_text(&self, needle: &str) -> bool {
        for _ in 0..100 {
            if self
                .pty_inputs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, b)| String::from_utf8_lossy(b).contains(needle))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for AttachmentTestHarness {
    fn drop(&mut self) {
        self.runtime.close();
        if let Some(h) = self.server_thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.tmp_dir);
    }
}

fn runtime_has_open_modal(rt: &ClientRuntime) -> bool {
    rt.prepare_scene(
        PlatformChrome::MacOs,
        1024.0,
        680.0,
        2.0,
        8.0,
        16.0,
        None,
        0,
        None,
        true,
    )
    .is_some_and(|p| p.scene.chrome.modal.is_some())
}

#[test]
fn test_local_drop_files_and_pasted_image_dib_save_and_modal_block() {
    let h = AttachmentTestHarness::spawn("local", true, Some(MAX_ATTACHMENT_BYTES), false, false);

    // 1. Local file drop escapes paths with spaces and pastes to active tab without disconnecting.
    h.runtime.handle_clipboard_paste(
        ClipboardPayload::Files(vec![
            PathBuf::from("/tmp/hello world.txt"),
            PathBuf::from("/tmp/plain.rs"),
        ]),
        false,
    );
    assert!(h.wait_for_pty_text("hello world.txt"));
    assert!(h.wait_for_pty_text("plain.rs"));
    assert_eq!(h.disconnect_count.load(Ordering::SeqCst), 0);

    // 2. Local image paste writes PNG to isolated paste_dir and pastes escaped path.
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Png(sample_png_bytes()), false);
    assert!(h.wait_for_pty_text(&h.paste_dir.to_string_lossy()));
    assert_eq!(h.disconnect_count.load(Ordering::SeqCst), 0);

    // 3. Local Win32 DIB paste decodes -> encodes PNG -> saves to paste_dir -> pastes path.
    let before_count = h.pty_inputs.lock().unwrap().len();
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Dib(sample_dib_bytes()), false);
    let mut got_dib = false;
    for _ in 0..100 {
        if h.pty_inputs.lock().unwrap().len() > before_count {
            got_dib = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(got_dib, "DIB paste should write PNG and emit PtyInput");
    assert_eq!(h.disconnect_count.load(Ordering::SeqCst), 0);

    // 4. Open modal blocks drop/paste into PTY.
    h.runtime.execute(WindowCommand::OpenSettings(None));
    let count_modal = h.pty_inputs.lock().unwrap().len();
    h.runtime.handle_clipboard_paste(
        ClipboardPayload::Files(vec![PathBuf::from("/tmp/blocked.txt")]),
        false,
    );
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        h.pty_inputs.lock().unwrap().len(),
        count_modal,
        "modal open must block file drop paste into terminal"
    );
}

#[test]
fn test_remote_old_server_without_max_attachment_bytes_shows_notice_and_zero_frames() {
    let h = AttachmentTestHarness::spawn("remote-old", false, None, false, false);
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Png(sample_png_bytes()), false);

    let mut opened_notice = false;
    for _ in 0..100 {
        if runtime_has_open_modal(&h.runtime) {
            opened_notice = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(opened_notice, "old server without max_attachment_bytes must show Notice modal");
    assert!(h.uploads.lock().unwrap().is_empty(), "must emit zero AttachmentUpload frames");
    assert!(h.pty_inputs.lock().unwrap().is_empty(), "must emit zero PtyInput frames");
    assert_eq!(h.disconnect_count.load(Ordering::SeqCst), 0);
}

#[test]
fn test_remote_out_of_order_batch_pastes_in_original_order_and_never_disconnects() {
    let h = AttachmentTestHarness::spawn(
        "remote-ooo",
        false,
        Some(MAX_ATTACHMENT_BYTES),
        true,
        false,
    );
    let f1 = h.tmp_dir.join("first.png");
    let f2 = h.tmp_dir.join("second.png");
    std::fs::write(&f1, sample_png_bytes()).unwrap();
    std::fs::write(&f2, sample_png_bytes()).unwrap();

    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Files(vec![f1, f2]), false);
    assert!(
        h.wait_for_pty_text("'/tmp/dorat-paste/first.png' '/tmp/dorat-paste/second.png'"),
        "out-of-order AttachmentUploaded replies must still paste in original drop order; got: {:?}",
        h.pty_inputs
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(h.uploads.lock().unwrap().len(), 2);
    assert_eq!(
        h.disconnect_count.load(Ordering::SeqCst),
        0,
        "P0-1: attachment upload MUST NOT disconnect active transport"
    );
}

#[test]
fn test_remote_non_image_or_failed_upload_never_falls_back_to_local_path() {
    let h = AttachmentTestHarness::spawn(
        "remote-fail",
        false,
        Some(MAX_ATTACHMENT_BYTES),
        false,
        true,
    );
    let txt_file = h.tmp_dir.join("secret_local.txt");
    std::fs::write(&txt_file, b"not an image").unwrap();
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Files(vec![txt_file]), false);

    let mut saw_notice = false;
    for _ in 0..100 {
        if runtime_has_open_modal(&h.runtime) {
            saw_notice = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_notice, "non-image drop in remote mode must show error Notice");
    assert!(h.uploads.lock().unwrap().is_empty());
    assert!(
        h.pty_inputs.lock().unwrap().is_empty(),
        "remote non-image drop must NEVER leak local file path into PtyInput"
    );

    // Dismiss notice, then drop a valid PNG when server replies AttachmentUploadFailed.
    let _ = h.runtime.handle_key_down(KeyDownInput {
        mods: dorat_core::keybindings::KeyMods::NONE,
        key: Some(dorat_core::keybindings::KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!runtime_has_open_modal(&h.runtime));

    let png_file = h.tmp_dir.join("valid.png");
    std::fs::write(&png_file, sample_png_bytes()).unwrap();
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Files(vec![png_file]), false);

    let mut saw_fail_notice = false;
    for _ in 0..100 {
        if runtime_has_open_modal(&h.runtime) {
            saw_fail_notice = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_fail_notice, "AttachmentUploadFailed must show error Notice");
    assert!(
        h.pty_inputs.lock().unwrap().is_empty(),
        "AttachmentUploadFailed must NEVER fall back to local path"
    );
    assert_eq!(h.disconnect_count.load(Ordering::SeqCst), 0);
}

#[test]
fn test_remote_tab_switch_before_upload_completes_does_not_paste_into_new_tab() {
    let mut view = WindowSessionView::new(ClientKind::RemoteDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "one"), make_tab("t2", "ws1", "two")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"t1"),
    })
    .unwrap();

    let (_batch, req_ids) = view.register_attachment_batch("t1".to_string(), 1);
    let _ = view.select_tab("t2".to_string());
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t2".to_string(),
        sync_id: 2,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"t2"),
    })
    .unwrap();

    let eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::AttachmentUploaded {
                request_id: req_ids[0],
                tab_id: "t1".to_string(),
                remote_path: "/tmp/dorat-paste/img.png".to_string(),
                escaped_path: "'/tmp/dorat-paste/img.png'".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
    assert!(
        eff.outbound.is_empty(),
        "stale upload for t1 must NOT paste into newly active tab t2"
    );

    // Also verify show_attachment_error opens a Notice modal cleanly.
    let mut err_eff = ViewEffects::default();
    view.show_attachment_error("boom".to_string(), &mut err_eff);
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene.chrome.modal.is_some_and(|m| m.static_labels.iter().any(|l| l.text.contains("boom"))));
}

#[test]
fn test_outbound_coalescer_and_partition_isolates_attachment_upload_uncompressed() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tx.send(WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"a"),
    })
    .unwrap();
    tx.send(WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"b"),
    })
    .unwrap();
    tx.send(WireFrame::AttachmentUpload {
        request_id: 7,
        tab_id: "t1".to_string(),
        filename_hint: "x.png".to_string(),
        data: Bytes::from(sample_png_bytes()),
    })
    .unwrap();
    tx.send(WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"c"),
    })
    .unwrap();

    let first = rx.try_recv().unwrap();
    let coalesced = coalesce_outbound_frames(first, &mut rx);
    assert_eq!(coalesced.len(), 3);
    assert!(matches!(&coalesced[0], WireFrame::PtyInput { data, .. } if data.as_ref() == b"ab"));
    assert!(matches!(&coalesced[1], WireFrame::AttachmentUpload { request_id: 7, .. }));
    assert!(matches!(&coalesced[2], WireFrame::PtyInput { data, .. } if data.as_ref() == b"c"));

    let parts = partition_outbound_for_send(&coalesced);
    assert_eq!(parts.len(), 3);
    assert!(!parts[0].0 && parts[0].1.len() == 1);
    assert!(parts[1].0 && parts[1].1.len() == 1);
    assert!(!parts[2].0 && parts[2].1.len() == 1);
}

#[test]
fn test_remote_mixed_drop_pastes_valid_before_error_and_respects_conn_gen_and_batch_cap() {
    // P2-02: cumulative batch budget strictly fits inside server paste directory budget.
    assert!(
        (dorat_core::attachment::MAX_ATTACHMENT_BATCH_BYTES as u64)
            < dorat_core::attachment::ATTACHMENT_DIR_MAX_BYTES,
        "MAX_ATTACHMENT_BATCH_BYTES must remain strictly below ATTACHMENT_DIR_MAX_BYTES"
    );

    // P2-03: registering a mixed batch with a deferred pre-validation error pastes valid paths
    // FIRST, then opens the error Notice modal (never suppressing the paste!).
    let mut view = WindowSessionView::new(ClientKind::RemoteDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "one")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"t1"),
    })
    .unwrap();

    let conn_gen_before = view.connection_gen();
    let (_batch, req_ids) = view.register_attachment_batch_with_error(
        "t1".to_string(),
        1,
        Some("Unsupported file skipped".to_string()),
    );
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .is_ok_and(|s| s.chrome.modal.is_none()),
        "deferred pre-validation error must NOT block paste while upload is in-flight"
    );
    let eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::AttachmentUploaded {
                request_id: req_ids[0],
                tab_id: "t1".to_string(),
                remote_path: "/tmp/dorat-paste/valid.png".to_string(),
                escaped_path: "'/tmp/dorat-paste/valid.png'".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        eff.outbound.len(),
        1,
        "P2-03: valid image path MUST paste before Notice modal opens"
    );
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene
            .chrome
            .modal
            .is_some_and(|m| m.static_labels.iter().any(|l| l.text.contains("Unsupported file skipped"))),
        "P2-03: deferred pre-validation error must display after successful paste"
    );

    // P2-04: disconnect bumps connection_gen so any in-flight blocking read aborts across reconnect.
    view.on_disconnected();
    assert!(view.connection_gen() > conn_gen_before);
}

#[test]
fn test_local_drop_bound_to_originating_tab_when_switched_before_dequeue() {
    let h = AttachmentTestHarness::spawn("p1-04-tab-bind", true, None, false, false);
    let valid_png = h.tmp_dir.join("slow.png");
    let drop_file = h.tmp_dir.join("bound_to_t1.txt");
    std::fs::write(&valid_png, sample_png_bytes()).unwrap();
    std::fs::write(&drop_file, b"hello").unwrap();

    // Queue a paste + drop while on t1, then switch to t2 immediately.
    // Even if the second job is still queued behind the first when the user switches away,
    // P1-04 ensures the job stays bound to t1 and NEVER pastes into t2!
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Png(sample_png_bytes()), false);
    h.runtime
        .handle_clipboard_paste(ClipboardPayload::Files(vec![drop_file]), false);
    h.runtime.select_tab_index(1);

    std::thread::sleep(Duration::from_millis(250));
    let inputs = h.pty_inputs.lock().unwrap();
    for (tid, _) in inputs.iter() {
        assert_ne!(
            tid, "t2",
            "P1-04: attachment job initiated on t1 must NEVER deliver into t2"
        );
    }
}
