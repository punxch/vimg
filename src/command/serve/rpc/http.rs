use super::{Fault, MAX_INTEGER, Session, cache};
use crate::{command::service_instance, ffmpeg_tools};
use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const BODY_LIMIT: usize = 64 * 1024;
const HEADER_LIMIT: usize = 8192;
const READ_LIMIT: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Init {
    protocol_major: u32,
    session: String,
    token: String,
    cache_dir: PathBuf,
}

pub(in crate::command::serve) fn run() -> anyhow::Result<()> {
    let mut line = Vec::new();
    io::stdin()
        .lock()
        .take(BODY_LIMIT as u64)
        .read_until(b'\n', &mut line)?;
    let init: Init = serde_json::from_slice(&line)
        .ok()
        .context("Invalid session init")?;
    ensure!(
        line.ends_with(b"\n")
            && init.protocol_major == 1
            && super::valid_id(&init.session)
            && init.token.len() == 64
            && init.token.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid session init"
    );
    let root = cache::session_root(&init.cache_dir)
        .ok()
        .context("Invalid cache directory")?;
    let _lock = service_instance::lock(&root.join(".gridthumb.lock"))?
        .context("Session already running")?;
    let cache = cache::Cache::open(root).ok().context("Cache unavailable")?;
    for tool in ["ffmpeg", "ffprobe"] {
        let executable = ffmpeg_tools::executable(tool);
        ensure!(
            executable.is_absolute() && executable.is_file(),
            "Missing {tool}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                executable.metadata()?.permissions().mode() & 0o111 != 0,
                "Not executable: {tool}"
            );
        }
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let host = Arc::new(address.to_string());
    let auth = Arc::new(format!("Bearer {}", init.token));
    let session = Arc::new(Session::default());
    let worker = {
        let session = session.clone();
        thread::spawn(move || session.worker(cache))
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = io::stdin().read_exact(&mut [0]);
        let _ = tx.send(());
    });
    let hello = json!({"port":address.port(), "session":init.session, "protocolMajor":1});
    writeln!(io::stdout(), "{hello}")?;
    io::stdout().flush()?;
    let mut requests = Vec::<thread::JoinHandle<()>>::new();
    let result = loop {
        if rx.try_recv().is_ok() || session.idle() || worker.is_finished() {
            break Ok(());
        }
        match listener.accept() {
            Ok((mut socket, _)) => {
                requests.retain(|t| !t.is_finished());
                if requests.len() >= 24 {
                    let _ = reply(&mut socket, "503 Service Unavailable", &[]);
                    continue;
                }
                let (host, auth, session) = (host.clone(), auth.clone(), session.clone());
                requests.push(thread::spawn(move || {
                    let _ = serve(socket, &host, &auth, &session);
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if rx.recv_timeout(Duration::from_millis(5)).is_ok() {
                    break Ok(());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(error) => break Err(error),
        }
    };
    drop(listener);
    session.stop();
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("Preview worker stopped"))?;
    Ok(result?)
}

fn serve(mut socket: TcpStream, host: &str, auth: &str, session: &Session) -> io::Result<()> {
    // Windows accepts sockets with the listener's nonblocking flag. A split
    // header or body must wait for the next packet up to our read deadline.
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(READ_LIMIT))?;
    let mut reader = BufReader::new(&mut socket);
    let deadline = Instant::now() + READ_LIMIT;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        reader
            .get_ref()
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        let data = reader.fill_buf()?;
        if data.is_empty() {
            return Ok(());
        }
        let n = data
            .iter()
            .position(|&b| b == b'\n')
            .map_or(data.len(), |i| i + 1);
        if head.len() + n > HEADER_LIMIT {
            return reply(&mut socket, "431 Request Header Fields Too Large", &[]);
        }
        head.extend_from_slice(&data[..n]);
        reader.consume(n);
    }
    let length = match content_length(&head, host, auth) {
        Err(status) => return reply(&mut socket, status, &[]),
        Ok(n) => n,
    };
    let mut body = vec![0; length];
    let mut remaining = body.as_mut_slice();
    while !remaining.is_empty() {
        reader
            .get_ref()
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        let n = reader.read(remaining)?;
        if n == 0 {
            return Ok(());
        }
        remaining = &mut remaining[n..];
    }
    let response = rpc(session, &body);
    reply(&mut socket, "200 OK", response.to_string().as_bytes())
}

pub(super) fn content_length(head: &[u8], host: &str, auth: &str) -> Result<usize, &'static str> {
    const BAD: &str = "400 Bad Request";
    let mut lines = std::str::from_utf8(head).map_err(|_| BAD)?.split("\r\n");
    if lines.next() != Some("POST /rpc HTTP/1.1") {
        return Err("405 Method Not Allowed");
    }
    let mut headers = std::collections::HashMap::new();
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(BAD)?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.contains(['\r', '\n', '\0'])
        {
            return Err(BAD);
        }
        let name = name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "origin" | "referer" | "forwarded" | "transfer-encoding" | "expect" | "via"
        ) || name.starts_with("x-forwarded-")
            || name.starts_with("proxy-")
            || headers
                .insert(name, value.trim_matches([' ', '\t']))
                .is_some()
        {
            return Err(BAD);
        }
    }
    if headers.get("host").copied() != Some(host) {
        return Err(BAD);
    }
    if headers.get("authorization").copied() != Some(auth) {
        return Err("401 Unauthorized");
    }
    let mut content_type = headers.get("content-type").ok_or(BAD)?.split(';');
    if !content_type
        .next()
        .unwrap()
        .trim()
        .eq_ignore_ascii_case("application/json")
        || !content_type.all(|s| s.trim().eq_ignore_ascii_case("charset=utf-8"))
    {
        return Err("415 Unsupported Media Type");
    }
    let value = headers.get("content-length").ok_or("411 Length Required")?;
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BAD);
    }
    let length = value.parse().map_err(|_| BAD)?;
    if length > BODY_LIMIT {
        return Err("413 Payload Too Large");
    }
    Ok(length)
}

fn reply(socket: &mut TcpStream, status: &str, body: &[u8]) -> io::Result<()> {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    socket.write_all(body)
}

pub(super) fn rpc(session: &Session, body: &[u8]) -> Value {
    let error = |id: &Value, code: i32, message: &str| json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}});
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return error(&Value::Null, -32700, "Parse error");
    };
    let id = &request["id"];
    if request["jsonrpc"] != "2.0"
        || !request["method"].is_string()
        || !(id.as_str().is_some_and(super::valid_id)
            || id.as_i64().is_some_and(|n| n.unsigned_abs() <= MAX_INTEGER))
    {
        return error(&Value::Null, -32600, "Invalid request");
    }
    match session.call(
        request["method"].as_str().unwrap(),
        request["params"].clone(),
    ) {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(Fault::Params) => error(id, -32602, "Invalid params"),
        Err(Fault::Method) => error(id, -32601, "Method not found"),
        Err(Fault::Busy) => error(id, -32000, "Busy"),
    }
}
