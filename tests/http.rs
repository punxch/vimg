#![allow(unused_crate_dependencies)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("gridthumb-rpc-{:016x}", fastrand::u64(..)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Service {
    child: Child,
    port: u16,
}

fn start(root: &Path) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gridthumb"))
        .args(["serve", "--transport", "http", "--ya", "no-such-command"])
        .current_dir(root)
        .env("FFREPORT", "file=leak.log:level=48")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let init = json!({"protocolMajor":1, "token":TOKEN, "session":"tests", "cacheDir":root});
    writeln!(child.stdin.as_mut().unwrap(), "{init}").unwrap();
    child
}

impl Service {
    fn new(root: &Path) -> Self {
        let mut child = start(root);
        let mut hello = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut hello)
            .unwrap();
        let hello: Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(hello["protocolMajor"], 1);
        assert_eq!(hello["session"], "tests");
        Self {
            child,
            port: hello["port"].as_u64().unwrap().try_into().unwrap(),
        }
    }

    fn request(&self, body: &str, token: &str, extra: &str) -> String {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(socket, "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}", self.port,body.len()).unwrap();
        let mut data = String::new();
        socket.read_to_string(&mut data).unwrap();
        data
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc":"2.0","method":method,"id":"call-1","params":params});
        let data = self.request(&body.to_string(), TOKEN, "");
        let (headers, body) = data.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"));
        let response: Value = serde_json::from_str(body).unwrap();
        assert_eq!(response["id"], "call-1");
        assert_eq!(response["jsonrpc"], "2.0");
        response
    }

    fn submit(&self, pane: &str, seq: u64, ticket: &str, path: &Path) -> Value {
        self.call(
            "preview.submit",
            json!({"pane":pane,"seq":seq,"ticket":ticket,"path":path,
            "mode":"static","formats":["image/jpeg"]}),
        )
    }

    fn finish(&self, ticket: &str) -> Value {
        self.next_result(ticket, 0, true)
    }

    fn animate(&self, pane: &str, seq: u64, ticket: &str, path: &Path) {
        let reply = self.call(
            "preview.submit",
            json!({"pane":pane,"seq":seq,"ticket":ticket,"path":path,
            "mode":"auto","formats":["image/jpeg","image/avif-sequence"]}),
        );
        assert_eq!(reply["result"]["accepted"], true, "{reply}");
    }

    fn acknowledge(&self, ticket: &str, jpeg: &Value) {
        let response = self.call(
            "preview.wait",
            json!({"ticket":ticket,"after":jpeg["rev"],"waitMs":0}),
        );
        assert_eq!(response["result"], *jpeg);
    }

    fn next_result(&self, ticket: &str, mut after: u64, final_only: bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline);
            let response = self.call(
                "preview.wait",
                json!({"ticket":ticket,"after":after,"waitMs":1000}),
            );
            let result = &response["result"];
            assert_eq!(result["ticket"], ticket, "{response}");
            let rev = result["rev"].as_u64().unwrap();
            assert!(rev >= after);
            if result["final"] == true || (!final_only && result["state"] == "ready" && rev > after)
            {
                return result.clone();
            }
            after = rev;
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.child.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                self.child.kill().unwrap();
                self.child.wait().unwrap();
                panic!("server did not stop on stdin EOF");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let mut log = String::new();
        self.child
            .stderr
            .as_mut()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(!log.contains(TOKEN) && !log.contains("视频") && !log.contains("gridthumb-rpc-"));
        let mut stdout = String::new();
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        assert!(stdout.is_empty());
    }
}

#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn slowly_fragmented_headers_and_body_still_receive_one_reply() {
    let dir = Directory::new();
    let service = Service::new(&dir.0);
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, service.port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let body =
        json!({"jsonrpc":"2.0", "id":7, "method":"capabilities", "params":{"protocolMajor":1}})
            .to_string();
    write!(
        socket,
        "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        service.port
    )
    .unwrap();
    thread::sleep(Duration::from_millis(100));
    write!(socket,"Authorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",body.len(), &body[..5]).unwrap();
    thread::sleep(Duration::from_millis(100));
    socket.write_all(&body.as_bytes()[5..]).unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    let response: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(response["id"], 7);
    assert_eq!(
        response["result"]["formats"],
        json!(["image/jpeg", "image/avif-sequence"])
    );
}

#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn handshake_authorization_and_exclusive_session() {
    let dir = Directory::new();
    let service = Service::new(&dir.0);
    assert!(!start(&dir.0).wait().unwrap().success());
    assert!(
        service
            .request("{}", "none", "")
            .starts_with("HTTP/1.1 401")
    );
    for header in [
        "Origin: https://example.com",
        "Host: example.com",
        "Content-Length: 2",
        "Transfer-Encoding: chunked",
    ] {
        assert!(
            service
                .request("{}", TOKEN, &format!("{header}\r\n"))
                .starts_with("HTTP/1.1 400")
        );
    }
    assert_eq!(
        service.call("capabilities", json!({"protocolMajor":1}))["result"]["formats"],
        json!(["image/jpeg", "image/avif-sequence"])
    );
    assert_eq!(
        service.call("capabilities", json!({"protocolMajor":2}))["error"]["code"],
        -32602
    );
    assert_eq!(service.call("test", json!({}))["error"]["code"], -32601);
    drop(service);
    drop(Service::new(&dir.0));
}

#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn shared_render_reselection_repair_and_restart() {
    let dir = Directory::new();
    let video = dir.0.join("视频 test.MKV");
    fs::copy("tests/fixtures/preview-drain.mkv", &video).unwrap();
    let service = Service::new(&dir.0);
    for (pane, ticket) in [("a", "a1"), ("b", "b1"), ("a", "a1")] {
        assert_eq!(
            service.submit(pane, 1, ticket, &video)["result"]["accepted"],
            true
        );
    }
    assert_eq!(
        service.submit("a", 1, "a1", &dir.0)["error"]["code"],
        -32602
    );
    let cancel = json!({"ticket":"a1","pane":"a","seq":1});
    assert_eq!(
        service.call("preview.cancel", cancel.clone())["result"]["cancelled"],
        true
    );
    assert_eq!(service.finish("a1")["state"], "cancelled");
    let grid = service.finish("b1");
    assert_eq!(grid["state"], "ready", "{grid}");
    assert_eq!(grid["cacheHit"], false);
    assert_eq!(grid["artifact"]["format"], "image/jpeg");
    let path = dir
        .0
        .join(grid["artifact"]["relativePath"].as_str().unwrap());
    assert_eq!(image::image_dimensions(&path).unwrap(), (480, 480));
    assert_eq!(
        service.submit("a", 2, "a2", &video)["result"]["accepted"],
        true
    );
    service.call("preview.cancel", cancel);
    assert_eq!(service.finish("a2")["cacheHit"], true);
    assert_eq!(
        service.submit("a", 1, "a1", &video)["error"]["code"],
        -32602
    );
    drop(service);
    let service = Service::new(&dir.0);
    service.submit("new", 1, "one", &video);
    assert_eq!(service.finish("one")["cacheHit"], true);
    for (seq, damaged) in [(2, path.clone()), (3, path.with_file_name("manifest.json"))] {
        fs::write(damaged, b"corrupt").unwrap();
        let ticket = format!("new-{seq}");
        service.submit("new", seq, &ticket, &video);
        let result = service.finish(&ticket);
        assert_eq!(result["cacheHit"], false, "{result}");
        assert_eq!(image::image_dimensions(&path).unwrap(), (480, 480));
    }
    fs::write(&video, b"invalid").unwrap();
    service.submit("new", 4, "bad", &video);
    assert_eq!(service.finish("bad")["reason"], "decode_failed");
    service.submit(
        "new",
        5,
        "unsupported",
        Path::new("https://example.test/path.mp4"),
    );
    assert_eq!(service.finish("unsupported")["reason"], "unsupported");
    assert!(!dir.0.join("leak.log").exists());
}

fn check_animation(path: &Path) {
    let tracks = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=index,nb_frames",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(tracks.status.success());
    let probe: Value = serde_json::from_slice(&tracks.stdout).unwrap();
    let track = probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["nb_frames"] == "30")
        .unwrap();
    let frames = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            &format!("0:{}", track["index"]),
            "-fps_mode",
            "passthrough",
            "-f",
            "framemd5",
            "-",
        ])
        .output()
        .unwrap();
    assert!(frames.status.success());
    let decoded = String::from_utf8(frames.stdout).unwrap();
    assert!(decoded.contains("#tb 0: 1/20"));
    assert!(decoded.contains("#dimensions 0: 480x480"));
    let hashes: Vec<_> = decoded
        .lines()
        .filter(|line| !line.starts_with('#'))
        .enumerate()
        .map(|(index, line)| {
            let fields: Vec<_> = line.split(',').map(str::trim).collect();
            assert_eq!(fields[2].parse::<usize>().unwrap(), index);
            assert_eq!(fields[3], "1");
            fields[5]
        })
        .collect();
    assert_eq!(hashes.len(), 30);
    assert_ne!(hashes[0], hashes[15]);
}

#[test]
#[ignore = "requires ffmpeg with libsvtav1 and ffprobe"]
fn cold_preview_waits_for_the_jpeg_reader_then_reuses_motion_after_restart() {
    let dir = Directory::new();
    let video = dir.0.join("视频 test.MKV");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=20:duration=3",
                "-c:v",
                "ffv1"
            ])
            .arg(&video)
            .status()
            .unwrap()
            .success()
    );
    let service = Service::new(&dir.0);
    service.animate("a", 1, "cold", &video);
    let jpeg = service.next_result("cold", 0, false);
    assert_eq!(jpeg["artifact"]["format"], "image/jpeg", "{jpeg}");
    assert_eq!(jpeg["final"], false);
    assert_eq!(jpeg["cacheHit"], false);
    thread::sleep(Duration::from_millis(350));
    assert_eq!(service.next_result("cold", 0, false), jpeg);
    let rev = jpeg["rev"].as_u64().unwrap();
    let movie = service.next_result("cold", rev, false);
    assert_eq!(
        movie["artifact"]["format"], "image/avif-sequence",
        "{movie}"
    );
    assert_eq!(movie["final"], true);
    assert_eq!(movie["cacheHit"], false);
    assert!(movie["rev"].as_u64().unwrap() > rev);
    let relative = movie["artifact"]["relativePath"].as_str().unwrap();
    assert!(relative.starts_with("assets/") && relative.ends_with("/grid.avif"));
    let path = dir.0.join(relative);
    assert!(path.metadata().unwrap().len() <= 16 * 1024 * 1024);
    check_animation(&path);
    assert!(
        dir.0
            .join(jpeg["artifact"]["relativePath"].as_str().unwrap())
            .is_file()
    );
    drop(service);
    let service = Service::new(&dir.0);
    service.animate("a", 1, "warm", &video);
    let hit = service.next_result("warm", 0, false);
    assert_eq!(hit["artifact"], movie["artifact"]);
    assert_eq!(hit["cacheHit"], true);
    assert_eq!(hit["final"], true);
    for (seq, damaged) in [(2, path.clone()), (3, path.with_file_name("manifest.json"))] {
        let ticket = format!("repair-{seq}");
        let file = fs::OpenOptions::new().write(true).open(&damaged).unwrap();
        file.set_len(32).unwrap();
        drop(file);
        service.animate("a", seq, &ticket, &video);
        let fallback = service.next_result(&ticket, 0, false);
        assert_eq!(fallback["artifact"], jpeg["artifact"]);
        assert_eq!(fallback["cacheHit"], true);
        let repaired = service.finish(&ticket);
        assert_eq!(repaired["artifact"], movie["artifact"]);
        assert_eq!(repaired["cacheHit"], false);
    }
    assert!(!dir.0.join("leak.log").exists());
}

#[test]
#[ignore = "requires ffmpeg with libsvtav1 and ffprobe"]
fn mixed_subscribers_keep_their_own_format_and_reader_progress() {
    let dir = Directory::new();
    let video = dir.0.join("shared.mkv");
    fs::copy("tests/fixtures/preview-drain.mkv", &video).unwrap();
    let service = Service::new(&dir.0);
    for pane in ["leaving", "watching", "late"] {
        service.animate(pane, 1, pane, &video);
    }
    service.submit("still", 1, "still", &video);
    let still = service.next_result("still", 0, false);
    assert_eq!(still["final"], true);
    assert_eq!(still["artifact"]["format"], "image/jpeg");
    for pane in ["leaving", "watching"] {
        let jpeg = service.next_result(pane, 0, false);
        assert_eq!(jpeg["artifact"], still["artifact"]);
        assert_eq!(jpeg["final"], false);
        service.acknowledge(pane, &jpeg);
    }
    service.call(
        "preview.cancel",
        json!({"pane":"leaving","seq":1,"ticket":"leaving"}),
    );
    assert_eq!(service.finish("leaving")["state"], "cancelled");
    let movie = service.finish("watching");
    assert_eq!(
        movie["artifact"]["format"], "image/avif-sequence",
        "{movie}"
    );
    assert_eq!(movie["cacheHit"], false);
    let late = service.next_result("late", 0, false);
    assert_eq!(late["artifact"], still["artifact"]);
    assert_eq!(late["final"], false);
    let reused = service.finish("late");
    assert_eq!(reused["artifact"], movie["artifact"]);
    assert_eq!(reused["cacheHit"], true);
    for (mode, formats) in [
        ("auto", json!(["image/jpeg"])),
        ("static", json!(["image/jpeg", "image/avif-sequence"])),
    ] {
        service.call(
            "preview.submit",
            json!({"pane":mode,"ticket":mode,"seq":2,
            "path":video,"mode":mode,"formats":formats}),
        );
        let grid = service.next_result(mode, 0, false);
        assert_eq!(grid["artifact"], still["artifact"]);
        assert_eq!(grid["final"], true);
    }
    assert_eq!(service.finish("still"), still);
}

#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn last_cancellation_and_source_replacement_preserve_the_jpeg() {
    let dir = Directory::new();
    let video = dir.0.join("change.mkv");
    fs::copy("tests/fixtures/preview-drain.mkv", &video).unwrap();
    let service = Service::new(&dir.0);
    service.animate("a", 1, "first", &video);
    let jpeg = service.next_result("first", 0, false);
    service.acknowledge("first", &jpeg);
    service.call(
        "preview.cancel",
        json!({"pane":"a","seq":1,"ticket":"first"}),
    );
    assert_eq!(service.finish("first")["state"], "cancelled");
    service.animate("a", 2, "next", &video);
    let next = service.next_result("next", 0, false);
    assert_eq!(next["artifact"], jpeg["artifact"]);
    assert_eq!(next["cacheHit"], true);
    fs::write(&video, b"replacement").unwrap();
    let failed = service.finish("next");
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["reason"], "source_changed");
    assert!(failed["rev"].as_u64().unwrap() > next["rev"].as_u64().unwrap());
    let path = dir
        .0
        .join(jpeg["artifact"]["relativePath"].as_str().unwrap());
    assert_eq!(image::open(path).unwrap().width(), 480);
}

#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn parent_eof_during_render_releases_source_and_session() {
    let dir = Directory::new();
    let video = dir.0.join("in-progress.mkv");
    fs::copy("tests/fixtures/preview-drain.mkv", &video).unwrap();
    let service = Service::new(&dir.0);
    service.submit("pane", 1, "active", &video);
    let reply = service.call(
        "preview.wait",
        json!({"ticket":"active","after":0,"waitMs":500}),
    );
    assert_eq!(reply["result"]["state"], "running");
    drop(service);
    fs::remove_file(video).unwrap();
    drop(Service::new(&dir.0));
}

#[cfg(unix)]
#[test]
#[ignore = "requires ffmpeg and ffprobe"]
fn interrupting_dds_reaps_its_listener_and_leaves_http_running() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Directory::new();
    let service = Service::new(&dir.0);
    let ya = dir.0.join("ya");
    fs::write(&ya, "#!/bin/sh\necho $$ > listener.pid\nexec sleep 10\n").unwrap();
    fs::set_permissions(&ya, fs::Permissions::from_mode(0o700)).unwrap();
    let mut dds = Command::new(env!("CARGO_BIN_EXE_gridthumb"))
        .args(["serve", "--ya"])
        .arg(ya)
        .current_dir(&dir.0)
        .env("TMPDIR", &dir.0)
        .spawn()
        .unwrap();
    let started = Instant::now();
    let pid = loop {
        if let Ok(text) = fs::read_to_string(dir.0.join("listener.pid"))
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid.to_string();
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = dds.kill();
            let _ = dds.wait();
            panic!("DDS listener did not start");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let signal = |flag: &str, id: &str| {
        Command::new("/bin/kill")
            .args([flag, id])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(signal("-INT", &dds.id().to_string()));
    let stopping = Instant::now();
    while dds.try_wait().unwrap().is_none() {
        if stopping.elapsed() > Duration::from_secs(3) {
            let _ = dds.kill();
            let _ = dds.wait();
            signal("-TERM", &pid);
            panic!("DDS did not stop");
        }
        thread::sleep(Duration::from_millis(10));
    }
    if signal("-0", &pid) {
        signal("-TERM", &pid);
        panic!("ya sub survived the DDS server");
    }
    let response = service.call("capabilities", json!({"protocolMajor":1}));
    assert_eq!(response["result"]["protocolMajor"], 1);
}

#[test]
#[ignore = "requires ffmpeg, ffprobe and the full 60-second idle timeout"]
fn idle_service_exits_with_parent_pipe_still_open() {
    let dir = Directory::new();
    let mut service = Service::new(&dir.0);
    let started = Instant::now();
    while let None = service.child.try_wait().unwrap() {
        assert!(started.elapsed() < Duration::from_secs(65));
        thread::sleep(Duration::from_millis(100));
    }
    assert!(started.elapsed() >= Duration::from_secs(59));
    assert!(service.child.wait().unwrap().success());
}
