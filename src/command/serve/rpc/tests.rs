use super::*;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

struct Fixtures(PathBuf);

impl Fixtures {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("grid-test-{:016x}", fastrand::u64(..)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, index: usize) -> PathBuf {
        let path = self.0.join(format!("{index}.mp4"));
        fs::write(&path, b"fixture").unwrap();
        path
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn submit(pane: &str, seq: u64, ticket: &str, path: &Path) -> Value {
    json!({"pane":pane,"seq":seq,"ticket":ticket,"path":path,"mode":"auto",
        "formats":[JPEG,"image/avif-sequence"]})
}

fn poll(session: &Session, ticket: &str) -> Value {
    session
        .call(
            "preview.wait",
            json!({"ticket":ticket,"after":0,"waitMs":0}),
        )
        .unwrap()
}

fn grid(profile: cache::Profile) -> Artifact {
    Artifact {
        key: "0123456789abcdef".into(),
        profile,
        width: 480,
        height: 480,
        hit: true,
    }
}

#[test]
fn a_static_subscriber_cannot_receive_a_shared_animation_hit() {
    let files = Fixtures::new();
    let path = files.file(1);
    let service = Session::default();
    service
        .call("preview.submit", submit("one", 1, "one", &path))
        .unwrap();
    let (_, _, run) = service.state.lock().unwrap().next().unwrap();
    let mut still = submit("two", 1, "two", &path);
    still["mode"] = json!("static");
    service.call("preview.submit", still).unwrap();
    let running = poll(&service, "two");
    assert_eq!(running["state"], "running");
    service.state.lock().unwrap().finish(Ok(grid(MOTION)));
    assert!(!run.is_cancelled());
    assert_eq!(
        poll(&service, "one")["artifact"]["format"],
        "image/avif-sequence"
    );
    assert_eq!(poll(&service, "two"), running);
    service.state.lock().unwrap().next().unwrap();
    service.state.lock().unwrap().finish(Ok(grid(STILL)));
    let reply = poll(&service, "two");
    assert_eq!(reply["artifact"]["format"], JPEG);
    assert_eq!(reply["final"], true);
}

#[test]
fn a_late_wait_joins_an_active_upgrade_and_only_the_last_cancel_stops_it() {
    let files = Fixtures::new();
    let path = files.file(1);
    let service = Session::default();
    for pane in ["first", "second", "unread"] {
        service
            .call("preview.submit", submit(pane, 1, pane, &path))
            .unwrap();
    }
    service.state.lock().unwrap().next().unwrap();
    service.state.lock().unwrap().finish(Ok(grid(STILL)));
    let jpeg = poll(&service, "unread");
    assert_eq!(jpeg["final"], false);
    let acknowledge = |ticket| {
        service
            .call(
                "preview.wait",
                json!({"ticket":ticket,"after":jpeg["rev"],"waitMs":0}),
            )
            .unwrap();
    };
    acknowledge("first");
    std::thread::sleep(DWELL);
    let (_, _, run) = service.state.lock().unwrap().next().unwrap();
    acknowledge("second");
    for pane in ["first", "second"] {
        service
            .call("preview.cancel", json!({"pane":pane,"seq":1,"ticket":pane}))
            .unwrap();
        assert_eq!(run.is_cancelled(), pane == "second");
        assert_eq!(poll(&service, pane)["state"], "cancelled");
    }
    service.state.lock().unwrap().finish(Err("decode_failed"));
    assert_eq!(poll(&service, "unread"), jpeg);
}

#[test]
fn only_the_last_cancel_interrupts_shared_work() {
    let files = Fixtures::new();
    let path = files.file(1);
    let service = Session::default();
    for pane in ["first", "second"] {
        service
            .call("preview.submit", submit(pane, 1, pane, &path))
            .unwrap();
    }
    let (_, _, run) = service.state.lock().unwrap().next().unwrap();
    assert_eq!(poll(&service, "first")["state"], "running");
    assert_eq!(poll(&service, "second")["state"], "running");
    let first = json!({"pane":"first", "seq":1,"ticket":"first"});
    for _ in 0..2 {
        service.call("preview.cancel", first.clone()).unwrap();
        assert!(!run.is_cancelled());
    }
    service
        .call(
            "preview.cancel",
            json!({"pane":"second","seq":1,"ticket":"second"}),
        )
        .unwrap();
    assert!(run.is_cancelled());
    service
        .call("preview.submit", submit("first", 2, "new", &path))
        .unwrap();
    service.state.lock().unwrap().finish(Err("decode_failed"));
    assert_eq!(poll(&service, "first")["state"], "cancelled");
    assert_eq!(poll(&service, "new")["state"], "queued");
}

#[test]
fn a_b_a_and_cancel_before_submit_cannot_revive_stale_tickets() {
    let files = Fixtures::new();
    let (a, b) = (files.file(1), files.file(2));
    let service = Session::default();
    let first = submit("p", 1, "first", &a);
    service.call("preview.submit", first.clone()).unwrap();
    let (_, _, run) = service.state.lock().unwrap().next().unwrap();
    service
        .call("preview.submit", submit("p", 2, "b", &b))
        .unwrap();
    service
        .call("preview.submit", submit("p", 3, "last", &a))
        .unwrap();
    assert!(run.is_cancelled());
    service
        .call(
            "preview.cancel",
            json!({"pane":"p","seq":1,"ticket":"first"}),
        )
        .unwrap();
    assert!(matches!(
        service.call("preview.submit", first),
        Err(Fault::Params)
    ));
    assert_eq!(poll(&service, "first")["state"], "cancelled");
    assert_eq!(poll(&service, "b")["state"], "cancelled");
    assert_eq!(poll(&service, "last")["seq"], 3);
    service
        .call(
            "preview.cancel",
            json!({"pane":"p","seq":4,"ticket":"future"}),
        )
        .unwrap();
    assert!(matches!(
        service.call("preview.submit", submit("p", 4, "future", &b)),
        Err(Fault::Params)
    ));
    assert_eq!(poll(&service, "last")["state"], "cancelled");
}

#[test]
fn capacity_counts_distinct_jobs_and_newest_request_gets_priority() {
    let files = Fixtures::new();
    let service = Session::default();
    let paths: Vec<_> = (0..=10).map(|i| files.file(i)).collect();
    for (i, path) in paths.iter().enumerate().take(10) {
        let pane = i.to_string();
        service
            .call("preview.submit", submit(&pane, 1, &pane, path))
            .unwrap();
    }
    let (source, _, _) = service.state.lock().unwrap().next().unwrap();
    assert_eq!(source, Source::read(&paths[9]).unwrap());
    assert!(matches!(
        service.call("preview.submit", submit("extra", 1, "eleven", &paths[10])),
        Err(Fault::Busy)
    ));
    service
        .call("preview.submit", submit("same", 1, "shared", &paths[9]))
        .unwrap();
    assert_eq!(poll(&service, "shared")["state"], "running");
    service
        .call("preview.submit", submit("priority", 1, "first", &paths[0]))
        .unwrap();
    service.state.lock().unwrap().finish(Err("decode_failed"));
    let (source, _, _) = service.state.lock().unwrap().next().unwrap();
    assert_eq!(source, Source::read(&paths[0]).unwrap());
    assert_eq!(poll(&service, "first")["state"], "running");
    assert_eq!(poll(&service, "shared")["reason"], "decode_failed");
}

#[test]
fn http_rejects_browser_proxy_and_ambiguous_headers() {
    let parse = |first: &str, extra: &str, len: &str| {
        let head = format!(
            "{first}\r\nHost: 127.0.0.1:1234\r\nAuthorization: Bearer token\r\nContent-Type: application/json; charset=utf-8\r\n{extra}Content-Length: {len}\r\n\r\n"
        );
        http::content_length(head.as_bytes(), "127.0.0.1:1234", "Bearer token")
    };
    const POST: &str = "POST /rpc HTTP/1.1";
    assert_eq!(parse(POST, "", "65536"), Ok(65536));
    for header in [
        "Origin: null",
        "Forwarded: test",
        "Content-Length: 4",
        "Transfer-Encoding: chunked",
        "X-Forwarded-Host: test",
        "Authorization: Bearer token",
    ] {
        assert!(parse(POST, &format!("{header}\r\n"), "2").is_err());
    }
    assert!(parse("GET /rpc HTTP/1.1", "", "2").is_err());
    assert!(parse("POST /other HTTP/1.1", "", "2").is_err());
    assert!(parse(POST, "", "65537").is_err());
}

#[test]
fn invalid_envelopes_and_sequences_produce_protocol_errors() {
    let service = Session::default();
    for (payload, code) in [(b"{".as_slice(), -32700), (b"[]".as_slice(), -32600)] {
        assert_eq!(http::rpc(&service, payload)["error"]["code"], code);
    }
    let payload = json!({"jsonrpc":"2.0","id":"test","method":"preview.submit",
        "params":submit("p",MAX_INTEGER+1,"t",Path::new("file.mp4"))});
    let reply = http::rpc(&service, payload.to_string().as_bytes());
    assert_eq!(reply["id"], "test");
    assert_eq!(reply["error"]["code"], -32602);
}

#[test]
fn file_identity_survives_rename_and_detects_equivalent_replacements() {
    let files = Fixtures::new();
    let path = files.file(1);
    let source = Source::read(&path).unwrap();
    let stamp = path.metadata().unwrap().modified().unwrap();
    assert!(source.current());
    fs::rename(&path, files.0.join("previous.mp4")).unwrap();
    let mut replacement = fs::File::create(&path).unwrap();
    replacement.write_all(b"fixture").unwrap();
    replacement.set_modified(stamp).unwrap();
    drop(replacement);
    assert!(!source.current());
    assert!(Source::read(Path::new("https://example.com/file.mov")).is_err());
    assert!(Source::read(Path::new("relative.mp4")).is_err());
}
