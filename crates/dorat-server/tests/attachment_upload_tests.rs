use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use dorat_core::attachment::{MAX_ATTACHMENT_BYTES, ShellOs, encode_rgba_to_png, escape_shell_path};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ServerControl, WireFrame,
};
use dorat_server::{ClientOutbound, ServerManager, ServerOpts};
use dorat_vt::vt_build_id;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 6];
        let _ = getrandom::fill(&mut rnd);
        let name = format!(
            "dorat-attach-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn opts(&self) -> ServerOpts {
        ServerOpts {
            config_path: self.path.join("config.toml"),
            state_dir: self.path.join("state"),
            history_dir: self.path.join("history"),
            attachment_dir: Some(self.path.join("paste")),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http: false,
            enable_cloudflare_tunnel: false,
            ..ServerOpts::default()
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn drain_controls(out: &mut ClientOutbound) -> Vec<ServerControl> {
    let mut ctrls = Vec::new();
    while let Some(frame) = out.try_next_frame() {
        if let Ok(Some(ctrl)) = frame.parse_server_control() {
            ctrls.push(ctrl);
        }
    }
    ctrls
}

async fn complete_hello(
    mgr: &Arc<ServerManager>,
    client_id: u64,
    out: &mut ClientOutbound,
) -> Vec<ServerControl> {
    mgr.process_client_control(
        client_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    drain_controls(out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_welcome_advertises_server_os_and_max_attachment_bytes() {
    let tmp = TempDirGuard::new("welcome-caps");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (cid, mut out) = mgr.register_client(false, None);
    let ctrls = complete_hello(&mgr, cid, &mut out).await;

    let welcome = ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::Welcome {
                server_os,
                max_attachment_bytes,
                ..
            } => Some((server_os.clone(), *max_attachment_bytes)),
            _ => None,
        })
        .expect("expected Welcome");

    assert_eq!(welcome.0.as_deref(), Some(std::env::consts::OS));
    assert_eq!(welcome.1, Some(MAX_ATTACHMENT_BYTES));
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_attachment_upload_valid_formats_saves_0600_ignores_hint_and_unicasts() {
    let tmp = TempDirGuard::new("valid-formats");
    let opts = tmp.opts();
    let attach_dir = opts.attachment_dir.clone().unwrap();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (client_a, mut out_a) = mgr.register_client(false, None);
    let (client_b, mut out_b) = mgr.register_client(false, None);
    let _ = complete_hello(&mgr, client_a, &mut out_a).await;
    let _ = complete_hello(&mgr, client_b, &mut out_b).await;

    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();

    let png_bytes = encode_rgba_to_png(1, 1, &[255, 0, 128, 255]).unwrap();
    let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
    let webp_bytes = b"RIFF\x12\x00\x00\x00WEBPVP8 ".to_vec();
    let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();

    let cases: &[(u64, &str, Vec<u8>)] = &[
        (101, "png", png_bytes),
        (102, "jpg", jpeg_bytes),
        (103, "webp", webp_bytes),
        (104, "gif", gif_bytes),
    ];

    for (req_id, expected_ext, payload) in cases {
        mgr.process_client_frame(
            client_a,
            WireFrame::AttachmentUpload {
                request_id: *req_id,
                tab_id: tab_id.clone(),
                filename_hint: "../../etc/passwd.exe".to_string(),
                data: Bytes::from(payload.clone()),
            },
        )
        .await
        .unwrap();

        let ctrls_a = drain_controls(&mut out_a);
        let uploaded = ctrls_a
            .iter()
            .find_map(|c| match c {
                ServerControl::AttachmentUploaded {
                    request_id,
                    tab_id: tid,
                    remote_path,
                    escaped_path,
                } => Some((*request_id, tid.clone(), remote_path.clone(), escaped_path.clone())),
                _ => None,
            })
            .expect("client_a must receive AttachmentUploaded");

        assert_eq!(uploaded.0, *req_id);
        assert_eq!(uploaded.1, tab_id);
        let path = PathBuf::from(&uploaded.2);
        assert!(
            path.starts_with(&attach_dir),
            "uploaded file {path:?} must stay inside isolated attachment_dir {attach_dir:?}"
        );
        let fname = path.file_name().unwrap().to_string_lossy();
        assert!(fname.starts_with("paste-"), "unexpected filename: {fname}");
        assert!(
            fname.ends_with(&format!(".{expected_ext}")),
            "expected .{expected_ext} suffix, got {fname}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), *payload);
        assert_eq!(
            uploaded.3,
            escape_shell_path(&uploaded.2, ShellOs::current())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "uploaded file must have 0600 permissions");
        }

        // Strict unicast isolation: client_b must NOT receive AttachmentUploaded.
        let ctrls_b = drain_controls(&mut out_b);
        assert!(
            !ctrls_b.iter().any(|c| matches!(
                c,
                ServerControl::AttachmentUploaded { .. }
                    | ServerControl::AttachmentUploadFailed { .. }
            )),
            "client_b must never receive unicast attachment responses meant for client_a"
        );
    }

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_attachment_upload_rejects_pre_hello_unknown_tab_invalid_magic_and_oversized() {
    let tmp = TempDirGuard::new("rejects");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");
    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();

    let png_bytes = encode_rgba_to_png(1, 1, &[1, 2, 3, 255]).unwrap();

    // 1. Pre-Hello upload must fail with hello_required.
    let (unauthed_id, mut unauthed_out) = mgr.register_client(false, None);
    mgr.process_client_frame(
        unauthed_id,
        WireFrame::AttachmentUpload {
            request_id: 1,
            tab_id: tab_id.clone(),
            filename_hint: "a.png".to_string(),
            data: Bytes::from(png_bytes.clone()),
        },
    )
    .await
    .unwrap();
    let ctrls = drain_controls(&mut unauthed_out);
    assert!(ctrls.iter().any(|c| matches!(
        c,
        ServerControl::Error { code, .. } if code == "hello_required"
    )));

    // Now complete Hello for client_a and observer client_b.
    let (client_a, mut out_a) = mgr.register_client(false, None);
    let (client_b, mut out_b) = mgr.register_client(false, None);
    let _ = complete_hello(&mgr, client_a, &mut out_a).await;
    let _ = complete_hello(&mgr, client_b, &mut out_b).await;

    // 2. Unknown tab_id -> invalid_tab (unicast only).
    mgr.process_client_frame(
        client_a,
        WireFrame::AttachmentUpload {
            request_id: 2,
            tab_id: "nonexistent-tab-id".to_string(),
            filename_hint: "a.png".to_string(),
            data: Bytes::from(png_bytes.clone()),
        },
    )
    .await
    .unwrap();
    let ctrls_a = drain_controls(&mut out_a);
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::AttachmentUploadFailed { request_id: 2, code, .. } if code == "invalid_tab"
    )));
    assert!(drain_controls(&mut out_b).is_empty());

    // 3. SVG disguised as .png -> unsupported_type.
    mgr.process_client_frame(
        client_a,
        WireFrame::AttachmentUpload {
            request_id: 3,
            tab_id: tab_id.clone(),
            filename_hint: "fake.png".to_string(),
            data: Bytes::from_static(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
        },
    )
    .await
    .unwrap();
    let ctrls_a = drain_controls(&mut out_a);
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::AttachmentUploadFailed { request_id: 3, code, .. } if code == "unsupported_type"
    )));

    // 4. Empty payload -> unsupported_type.
    mgr.process_client_frame(
        client_a,
        WireFrame::AttachmentUpload {
            request_id: 4,
            tab_id: tab_id.clone(),
            filename_hint: "empty.png".to_string(),
            data: Bytes::new(),
        },
    )
    .await
    .unwrap();
    let ctrls_a = drain_controls(&mut out_a);
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::AttachmentUploadFailed { request_id: 4, code, .. } if code == "unsupported_type"
    )));

    // 5. Oversized payload (MAX_ATTACHMENT_BYTES + 1) -> too_large.
    let mut oversized = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
    oversized[..png_bytes.len()].copy_from_slice(&png_bytes);
    mgr.process_client_frame(
        client_a,
        WireFrame::AttachmentUpload {
            request_id: 5,
            tab_id: tab_id.clone(),
            filename_hint: "huge.png".to_string(),
            data: Bytes::from(oversized),
        },
    )
    .await
    .unwrap();
    let ctrls_a = drain_controls(&mut out_a);
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::AttachmentUploadFailed { request_id: 5, code, .. } if code == "too_large"
    )));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_attachment_upload_shutdown_cleans_up_tracked_files_only() {
    let tmp = TempDirGuard::new("shutdown-cleanup");
    let opts = tmp.opts();
    let attach_dir = opts.attachment_dir.clone().unwrap();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    // Place an unrelated file in attachment_dir that must NOT be deleted on shutdown.
    let keep_path = attach_dir.join("keep.txt");
    std::fs::write(&keep_path, b"do-not-delete").unwrap();

    let (cid, mut out) = mgr.register_client(false, None);
    let _ = complete_hello(&mgr, cid, &mut out).await;
    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();

    let png_bytes = encode_rgba_to_png(1, 1, &[10, 20, 30, 255]).unwrap();
    mgr.process_client_frame(
        cid,
        WireFrame::AttachmentUpload {
            request_id: 77,
            tab_id,
            filename_hint: "shot.png".to_string(),
            data: Bytes::from(png_bytes),
        },
    )
    .await
    .unwrap();

    let uploaded_path = drain_controls(&mut out)
        .into_iter()
        .find_map(|c| match c {
            ServerControl::AttachmentUploaded { remote_path, .. } => Some(PathBuf::from(remote_path)),
            _ => None,
        })
        .expect("expected AttachmentUploaded");
    assert!(uploaded_path.exists());

    mgr.shutdown();

    assert!(
        !uploaded_path.exists(),
        "tracked uploaded attachment must be deleted on ServerManager::shutdown()"
    );
    assert!(
        keep_path.exists(),
        "unrelated file in attachment_dir must remain untouched"
    );
}
