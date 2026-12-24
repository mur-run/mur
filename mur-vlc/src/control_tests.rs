use super::*;
use std::sync::mpsc;

/// Answers every request with `body` and reports the raw request heads.
fn fake_vlc(body: &'static str) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if tx.send(String::from_utf8_lossy(&head).into()).is_err() {
                break;
            }
        }
    });
    (port, rx)
}

fn vlc_at(home: &Path, port: u16) -> Vlc {
    let vlc = Vlc::new(home).unwrap();
    create_private_dir(&vlc.dir).unwrap();
    let end = Endpoint {
        port,
        password: "pw".into(),
        profile: None,
    };
    write_private(&vlc.endpoint_path(), &serde_json::to_vec(&end).unwrap()).unwrap();
    vlc
}

#[test]
fn nothing_started_yet_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let err = Vlc::new(home.path()).unwrap().status().unwrap_err();
    assert!(matches!(err, VlcError::NotRunning), "{err}");
}

#[test]
fn a_vlc_that_was_quit_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = vlc_at(home.path(), port).status().unwrap_err();
    assert!(matches!(err, VlcError::NotRunning), "{err}");
}

#[test]
fn the_input_cannot_add_query_parameters() {
    let home = tempfile::tempdir().unwrap();
    let (port, heads) = fake_vlc("<root><state>playing</state></root>");
    let status = vlc_at(home.path(), port)
        .open("https://h/v?a=1&option=:sout=x y")
        .unwrap();
    assert_eq!(status.state, "playing");
    let play = heads.iter().find(|h| h.contains("in_play")).unwrap();
    let line = play.lines().next().unwrap();
    assert!(!line.contains("&option"), "{line}");
    assert!(line.contains("%26option%3D%3Asout%3Dx%20y"), "{line}");
}

#[test]
fn a_half_written_frame_is_not_returned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.png");
    fs::write(&path, b"\x89PNG").unwrap();
    assert!(finished_png(File::open(&path).unwrap()).unwrap().is_none());
    fs::write(&path, [b"\x89PNG".as_slice(), PNG_END].concat()).unwrap();
    let mut got = Vec::new();
    let mut file = finished_png(File::open(&path).unwrap()).unwrap().unwrap();
    file.read_to_end(&mut got).unwrap();
    assert!(got.starts_with(b"\x89PNG"));
}

/// A confined VLC writes this folder; the process reading it is not confined.
#[cfg(unix)]
#[test]
fn taking_a_frame_never_follows_a_link_vlc_planted() {
    use std::os::unix::fs::symlink;
    let png = [b"\x89PNG".as_slice(), PNG_END].concat();
    let setup = || {
        let home = tempfile::tempdir().unwrap();
        let private = home.path().join("private");
        fs::create_dir(&private).unwrap();
        fs::write(private.join("a.png"), &png).unwrap();
        let (port, _heads) = fake_vlc("<root/>");
        let vlc = vlc_at(home.path(), port);
        create_private_dir(&vlc.home_dir()).unwrap();
        (home, private, vlc, _heads)
    };

    // The whole folder swapped for a link.
    let (_home, private, vlc, _heads) = setup();
    symlink(&private, vlc.snapshot_dir()).unwrap();
    assert!(vlc.snapshot().is_err());
    assert!(private.join("a.png").exists(), "deleted through the link");

    // One frame that is a link, planted while we wait for it.
    let (_home, private, vlc, _heads) = setup();
    create_private_dir(&vlc.snapshot_dir()).unwrap();
    let link = vlc.snapshot_dir().join("b.png");
    let target = private.join("a.png");
    let planter = std::thread::spawn(move || {
        std::thread::sleep(POLL * 3);
        symlink(target, link).unwrap();
    });
    let got = vlc.snapshot();
    planter.join().unwrap();
    assert!(matches!(got, Err(VlcError::NoFrame)), "{got:?}");
}

#[cfg(unix)]
#[test]
fn a_private_folder_swapped_for_a_link_is_refused() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim");
    fs::create_dir(&victim).unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&victim, dir.path().join("home")).unwrap();
    assert!(create_private_dir(&dir.path().join("home")).is_err());
    let mode = fs::metadata(&victim).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "changed through the link");
}

/// VLC rewrites its config as it quits, which can be after its replacement's
/// was written.
#[test]
fn a_quitting_vlc_cannot_replace_the_next_ones_password() {
    let home = tempfile::tempdir().unwrap();
    let vlc = Vlc::new(home.path()).unwrap();
    let end = |port, password: &str| Endpoint {
        port,
        password: password.into(),
        profile: None,
    };
    let old = vlc.write_config(&end(1001, "old")).unwrap();
    let new = vlc.write_config(&end(1002, "new")).unwrap();
    assert!(!old.exists(), "a dead password was left behind");
    fs::write(&old, config_text("old")).unwrap();
    assert_eq!(fs::read_to_string(new).unwrap(), config_text("new"));
}

#[cfg(unix)]
#[test]
fn the_password_is_private_on_disk_and_absent_from_argv() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("vlcrc");
    write_private(&config, config_text("hunter2").as_bytes()).unwrap();
    let mode = fs::metadata(&config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // A stand-in for VLC that records its arguments.
    let program = dir.path().join("vlc");
    let out = dir.path().join("argv");
    fs::write(
        &program,
        format!("#!/bin/sh\necho \"$@\" > '{}'\n", out.display()),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    launch(Command::new(&program), &config, 1234, dir.path())
        .unwrap()
        .wait()
        .unwrap();
    let argv = fs::read_to_string(out).unwrap();
    assert!(argv.contains("--http-port=1234"), "{argv}");
    assert!(!argv.contains("hunter2"), "{argv}");
}
