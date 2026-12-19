#![allow(unused_crate_dependencies)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

// A real child process owns the subscription pipe. A shell wrapper can leave
// descendants holding that pipe open after the subscriber is killed.
const YA: &str = r#"
use std::{env, fs, io::{self, Write}, path::Path, thread, time::Duration};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    match args[0].as_str() {
        "sub" => {
            assert!(args[1].contains("vimg-gridthumb-deliver"));
            let lock = fs::File::create("listener.lock").unwrap();
            lock.try_lock().unwrap();
            loop {
                if let Ok(line) = fs::read_to_string("inbox") {
                    fs::remove_file("inbox").unwrap();
                    if line == "disconnect" { return }
                    println!("{line}");
                    io::stdout().flush().unwrap();
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        "pub-to" => {
            println!("publisher output must not enter the desktop protocol");
            assert_eq!(args[3], "--json");
            if Path::new("block").exists() {
                let lock = fs::File::create("publisher.lock").unwrap();
                lock.try_lock().unwrap();
                fs::write("blocked", "").unwrap();
                thread::sleep(Duration::from_secs(30));
            }
            let temp = format!("{}.tmp", args[2]);
            fs::write(&temp, &args[4]).unwrap();
            fs::rename(temp, &args[2]).unwrap();
        }
        _ => panic!("unexpected ya arguments"),
    }
}
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("gt-managed-{:016x}", fastrand::u64(..)));
        fs::create_dir(&root).unwrap();
        let mut rustc = Command::new("rustc")
            .current_dir(&root)
            .args(["--edition=2024", "--crate-name", "ya", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        rustc
            .stdin
            .take()
            .unwrap()
            .write_all(YA.as_bytes())
            .unwrap();
        assert!(rustc.wait().unwrap().success());
        Self(root)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gridthumb"));
        command
            .current_dir(&self.0)
            .args(["serve", "--managed-stdio"]);
        for key in ["TMPDIR", "TEMP", "TMP"] {
            command.env(key, &self.0);
        }
        command
    }

    fn start(&self, workers: u8) -> Service {
        let mut child = self
            .command()
            .arg("-j")
            .arg(workers.to_string())
            .arg("--ya")
            .arg(self.0.join(format!("ya{}", std::env::consts::EXE_SUFFIX)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Service { child, lines: rx }
    }

    fn send(&self, line: &str) {
        let inbox = self.0.join("inbox");
        wait_until(|| !inbox.exists());
        let tmp = self.0.join("sending");
        fs::write(&tmp, line).unwrap();
        fs::rename(tmp, inbox).unwrap();
    }

    fn reply(&self, event: &str) -> Value {
        let path = self.0.join(event);
        wait_until(|| path.exists());
        let response = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        serde_json::from_str(&response).unwrap()
    }

    fn session(&self) -> String {
        self.send(r#"vimg-gridthumb-ping,0,15,{"token":9}"#);
        let ready = self.reply("gridthumb-service-ready");
        assert_eq!(ready["token"], 9);
        ready["delivery_session"].as_str().unwrap().to_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Service {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Service {
    fn ask(&mut self, request: Value) -> Value {
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
        let line = self.lines.recv_timeout(Duration::from_secs(8)).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn gates(&mut self, paused: bool, accepting: bool) -> Value {
        let state = self.ask(json!({"cmd": "set", "paused": paused, "accepting": accepting}));
        assert_eq!(state["paused"], paused);
        assert_eq!(state["accepting"], accepting);
        state
    }

    fn state(&mut self) -> Value {
        self.ask(json!({"cmd": "state"}))
    }

    fn quit(mut self, root: &Path, eof: bool) {
        if !eof {
            writeln!(self.child.stdin.as_mut().unwrap(), r#"{{"cmd":"stop"}}"#).unwrap();
        }
        drop(self.child.stdin.take());
        wait_until(|| self.child.try_wait().unwrap().is_some());
        assert!(self.child.wait().unwrap().success());
        fs::File::open(root.join("listener.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
        if root.join("blocked").exists() {
            fs::File::open(root.join("publisher.lock"))
                .unwrap()
                .try_lock()
                .unwrap();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(8);
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.wait();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for DDS");
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn desktop_controls_live_dds_admission_dispatch_and_shutdown() {
    let fixture = Fixture::new();
    let mut service = fixture.start(2);
    let initial = service.gates(true, true);
    assert_eq!(initial["workers"], 2);
    assert_eq!(initial["capacity"], 10);
    assert_eq!(initial["listening"], true);
    let conflict = fixture.command().output().unwrap();
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("already running"));

    let session = fixture.session();
    let delivery = |number| {
        let body = json!({"session":session,"request_id":number,
            "file":format!("电影 {number}.mkv"),"cache":format!("{number}.avif")});
        fixture.send(&format!("vimg-gridthumb-deliver,0,15,{body}"));
        let receipt = fixture.reply("gridthumb-delivery");
        assert_eq!(receipt["request_id"], number);
        receipt["status"].as_str().unwrap().to_owned()
    };
    assert_eq!(delivery(1), "accepted");
    let queued = service.gates(true, false);
    assert_eq!(queued["jobs"][0]["phase"], "queued");
    assert_eq!(queued["jobs"][0]["file"], "电影 1.mkv");
    assert_eq!(delivery(1), "accepted");
    assert_eq!(delivery(2), "busy");
    fixture.send(r#"vimg-gridthumb-request,0,15,{"file":"blocked.mkv","cache":"blocked.avif","latest":true}"#);
    assert_eq!(fixture.session(), session);
    assert_eq!(service.state()["jobs"], queued["jobs"]);
    fixture.send(r#"vimg-gridthumb-cancel,0,15,{"cache":"1.avif","request_id":1}"#);
    wait_until(|| service.state()["jobs"] == json!([]));
    assert_eq!(service.state()["recent"][0]["phase"], "cancelled");

    service.gates(true, true);
    assert_eq!(delivery(2), "busy");
    assert_eq!(delivery(3), "accepted");
    service.gates(false, false);
    assert_eq!(delivery(4), "busy");
    wait_until(|| service.state()["failed"] == 1);
    let failed = service.state();
    assert_eq!(failed["recent"][0]["phase"], "failed");
    assert!(failed["recent"][0]["detail"].is_string());
    service.gates(false, true);
    assert_eq!(delivery(5), "accepted");
    wait_until(|| service.state()["failed"] == 2);
    service.gates(true, true);
    assert_eq!(delivery(6), "accepted");
    fixture.send("disconnect");
    wait_until(|| service.state()["listening"] == false);
    assert!(service.state()["error"].is_string());
    wait_until(|| service.state()["listening"] == true);
    assert_eq!(service.state()["jobs"][0]["file"], "电影 6.mkv");
    fs::write(fixture.0.join("block"), "").unwrap();
    fixture.send(r#"vimg-gridthumb-ping,0,15,{"token":10}"#);
    wait_until(|| fixture.0.join("blocked").exists());
    service.quit(&fixture.0, false);
    fs::remove_file(fixture.0.join("block")).unwrap();

    let mut restarted = fixture.start(2);
    let state = restarted.gates(true, true);
    assert_eq!(state["jobs"], json!([]));
    assert_eq!(state["recent"], json!([]));
    assert_ne!(fixture.session(), session);
    fixture.send("disconnect");
    wait_until(|| restarted.state()["listening"] == false);
    restarted.quit(&fixture.0, true);

    let mut missing = fixture
        .command()
        .args(["--ya", "missing-test-ya"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        missing.stdin.as_mut().unwrap(),
        r#"{{"cmd":"set","paused":false,"accepting":true}}"#
    )
    .unwrap();
    let error = missing.wait_with_output().unwrap();
    assert!(!error.status.success());
    assert!(error.stdout.is_empty());
    assert!(String::from_utf8_lossy(&error.stderr).contains("missing-test-ya"));
    assert!(
        !fixture
            .command()
            .args(["--transport", "http"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
#[ignore = "requires ffmpeg with libsvtav1 and ffprobe"]
fn pause_allows_a_real_render_to_finish_and_stop_cleans_an_active_refresh() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("video.mkv"),
        include_bytes!("fixtures/preview-drain.mkv"),
    )
    .unwrap();
    let mut service = fixture.start(1);
    service.gates(false, true);
    let render = |refresh| {
        let body = json!({"file":"video.mkv","cache":"preview.avif","refresh":refresh});
        fixture.send(&format!("vimg-gridthumb-request,0,0,{body}"));
    };
    render(false);
    wait_until(|| service.state()["jobs"][0]["phase"] == "running");
    service.gates(true, true);
    wait_until(|| service.state()["completed"] == 1);
    assert_eq!(service.state()["recent"][0]["phase"], "completed");
    let completed = fs::read(fixture.0.join("preview.avif")).unwrap();
    render(false);
    wait_until(|| service.state()["jobs"][0]["phase"] == "queued");
    service.gates(false, true);
    wait_until(|| service.state()["completed"] == 2);
    assert_eq!(service.state()["recent"][0]["phase"], "cached");
    render(true);
    wait_until(|| service.state()["jobs"][0]["phase"] == "running");
    service.quit(&fixture.0, false);
    assert_eq!(fs::read(fixture.0.join("preview.avif")).unwrap(), completed);
    for file in fs::read_dir(&fixture.0).unwrap() {
        let name = file.unwrap().file_name();
        assert!(!name.to_string_lossy().contains(".tmp"), "{name:?}");
    }
}
