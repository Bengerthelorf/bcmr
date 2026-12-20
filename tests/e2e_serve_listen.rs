#![cfg(unix)]

#[tokio::test]
async fn serve_listen_tcp_handshake_and_put() {
    use bcmr::core::protocol::{read_message, write_message, Message, PROTOCOL_VERSION};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpStream;
    use tokio::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("tcp_roundtrip.bin");

    let bin = env!("CARGO_BIN_EXE_bcmr");
    let mut child = Command::new(bin)
        .args(["serve", "--listen", "127.0.0.1:0", "--root"])
        .arg(dir.path())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut stdout = BufReader::new(stdout);
    let mut line = String::new();
    stdout.read_line(&mut line).await.unwrap();
    assert!(
        line.starts_with("LISTENING "),
        "expected 'LISTENING <addr>' announcement, got {line:?}"
    );
    let addr: std::net::SocketAddr = line
        .trim_start_matches("LISTENING ")
        .trim()
        .parse()
        .expect("parseable SocketAddr in announce line");

    let sock = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = sock.into_split();

    write_message(
        &mut writer,
        &Message::Hello {
            version: PROTOCOL_VERSION,
            caps: 0,
        },
    )
    .await
    .unwrap();
    match read_message(&mut reader).await.unwrap().unwrap() {
        Message::Welcome { version, .. } => {
            assert_eq!(version, PROTOCOL_VERSION);
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    let payload = b"hello";
    write_message(
        &mut writer,
        &Message::Put {
            path: "tcp_roundtrip.bin".to_string(),
            size: payload.len() as u64,
            offset: 0,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    write_message(
        &mut writer,
        &Message::Data {
            payload: payload.to_vec(),
        },
    )
    .await
    .unwrap();
    write_message(&mut writer, &Message::Done).await.unwrap();

    match read_message(&mut reader).await.unwrap().unwrap() {
        Message::Ok { hash } => {
            assert!(hash.is_some(), "PUT reply should carry a hash");
        }
        other => panic!("expected Ok, got {other:?}"),
    }

    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload);

    drop(writer);
    drop(reader);
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn serve_listen_does_not_offer_direct_tcp_cap() {
    use bcmr::core::protocol::{
        read_message, write_message, Message, CAP_DIRECT_TCP, PROTOCOL_VERSION,
    };
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpStream;

    let bin = env!("CARGO_BIN_EXE_bcmr");
    let dir = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(bin)
        .args(["serve", "--listen", "127.0.0.1:0", "--root"])
        .arg(dir.path())
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stdout = BufReader::new(stdout);
    let mut line = String::new();
    stdout.read_line(&mut line).await.unwrap();
    let addr: std::net::SocketAddr = line
        .trim_start_matches("LISTENING ")
        .trim()
        .parse()
        .unwrap();

    let sock = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = sock.into_split();
    write_message(
        &mut writer,
        &Message::Hello {
            version: PROTOCOL_VERSION,
            caps: CAP_DIRECT_TCP,
        },
    )
    .await
    .unwrap();
    match read_message(&mut reader).await.unwrap().unwrap() {
        Message::Welcome { caps, .. } => {
            assert_eq!(
                caps & CAP_DIRECT_TCP,
                0,
                "TCP-transport server must not offer CAP_DIRECT_TCP, got caps={caps:#x}"
            );
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    drop(writer);
    drop(reader);
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn listener_refuses_implicit_broad_and_non_loopback_access() {
    use std::process::Stdio;
    use tokio::process::Command;
    use tokio::time::{timeout, Duration};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let dedicated = dir.path().join("dedicated");
    std::fs::create_dir(&dedicated).unwrap();
    for (addr, root, expected) in [
        ("127.0.0.1:0", None, "--root"),
        ("127.0.0.1:0", Some(std::path::Path::new("/")), "--root"),
        ("127.0.0.1:0", Some(home.as_path()), "--root"),
        ("127.0.0.1:0", Some(alias.as_path()), "--root"),
        ("127.0.0.1:0", Some(dir.path()), "--root"),
        ("0.0.0.0:0", Some(dedicated.as_path()), "loopback"),
        ("[::]:0", Some(dedicated.as_path()), "loopback"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcmr"));
        command
            .args(["serve", "--listen", addr])
            .env("HOME", &home)
            .env("BCMR_UNSAFE_LAN_LISTEN", "1")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(root) = root {
            command.arg("--root").arg(root);
        }
        let result = timeout(Duration::from_secs(5), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(!result.status.success(), "{addr} {root:?}");
        assert!(!String::from_utf8_lossy(&result.stdout).contains("LISTENING"));
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains(expected), "{addr} {root:?}: {error}");
    }
}

#[tokio::test]
async fn listener_reaps_finished_sessions_and_retains_the_original_directory() {
    use bcmr::core::protocol::{read_message, write_message, Message, PROTOCOL_VERSION};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Duration};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dedicated");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("probe"), b"safe").unwrap();
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_bcmr"))
        .args(["serve", "--listen", "127.0.0.1:0", "--root"])
        .arg(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(12), async {
        let mut output = BufReader::new(server.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        let addr: std::net::SocketAddr = line
            .trim()
            .strip_prefix("LISTENING ")
            .unwrap()
            .parse()
            .unwrap();
        for i in 0..35 {
            if i == 18 {
                std::fs::rename(&root, dir.path().join("moved")).unwrap();
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("probe"), b"unrelated").unwrap();
            }
            let mut socket = TcpStream::connect(addr).await.unwrap();
            write_message(
                &mut socket,
                &Message::Hello {
                    version: PROTOCOL_VERSION,
                    caps: 0,
                },
            )
            .await
            .unwrap();
            assert!(matches!(
                read_message(&mut socket).await.unwrap(),
                Some(Message::Welcome { .. })
            ));
            write_message(
                &mut socket,
                &Message::Stat {
                    path: "probe".into(),
                },
            )
            .await
            .unwrap();
            let response = read_message(&mut socket).await.unwrap();
            assert!(
                matches!(
                    response,
                    Some(Message::StatResponse {
                        size: 4,
                        is_dir: false,
                        ..
                    })
                ),
                "session {i} {response:?}"
            );
        }
    })
    .await
    .expect("the session limit must allow new clients after disconnect");
    server.kill().await.unwrap();
}
