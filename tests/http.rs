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
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut after = 0;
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
            if result["final"] == true {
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
    assert_eq!(response["result"]["formats"], json!(["image/jpeg"]));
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
        json!(["image/jpeg"])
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
