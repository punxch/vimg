use crate::wire::{Request, Snapshot};
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(350);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
pub enum Intent {
    Set { paused: bool, accepting: bool },
    Restart,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Starting,
    Connected,
    Stopping,
    Offline(String),
    Exited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub link: Link,
    pub snapshot: Snapshot,
    pub pid: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Run,
    Restart,
    Quit,
}

struct Control {
    state: State,
    paused: bool,
    accepting: bool,
    action: Action,
    reply: Option<Result<Snapshot>>,
}

impl Control {
    fn reset(&mut self, link: Link) {
        self.state = State {
            link,
            snapshot: Snapshot {
                paused: self.paused,
                accepting: self.accepting,
                ..Snapshot::default()
            },
            pid: None,
        };
        self.reply = None;
    }
}

struct Mailbox {
    control: Mutex<Control>,
    changed: Condvar,
}

pub struct Supervisor {
    mailbox: Arc<Mailbox>,
    worker: Option<JoinHandle<()>>,
}

impl Supervisor {
    pub fn start(cli: PathBuf, ya: PathBuf, jobs: u8) -> Self {
        Self::launch(move || {
            let sibling = cli.with_file_name(format!("ya{}", std::env::consts::EXE_SUFFIX));
            let ya = if ya.as_os_str() == "ya" && sibling.is_file() {
                &sibling
            } else {
                &ya
            };
            let mut command = Command::new(&cli);
            command
                .args(["serve", "--managed-stdio", "--ya"])
                .arg(ya)
                .arg("-j")
                .arg(jobs.to_string());
            command
        })
    }

    fn launch(command: impl Fn() -> Command + Send + 'static) -> Self {
        let mailbox = Arc::new(Mailbox {
            control: Mutex::new(Control {
                state: State {
                    link: Link::Starting,
                    snapshot: Snapshot {
                        accepting: true,
                        ..Snapshot::default()
                    },
                    pid: None,
                },
                paused: false,
                accepting: true,
                action: Action::Run,
                reply: None,
            }),
            changed: Condvar::new(),
        });
        let owner = mailbox.clone();
        let worker = thread::spawn(move || owner.run(command));
        Self {
            mailbox,
            worker: Some(worker),
        }
    }

    pub fn send(&self, intent: Intent) {
        let mut control = self.mailbox.control.lock().unwrap();
        if control.action == Action::Quit {
            return;
        }
        match intent {
            Intent::Set { paused, accepting } => {
                control.paused = paused;
                control.accepting = accepting;
                if matches!(control.state.link, Link::Offline(_)) {
                    control.state.snapshot.paused = paused;
                    control.state.snapshot.accepting = accepting;
                }
            }
            Intent::Restart => control.action = Action::Restart,
            Intent::Quit => control.action = Action::Quit,
        }
        self.mailbox.changed.notify_one();
    }

    pub fn latest(&self) -> State {
        self.mailbox.control.lock().unwrap().state.clone()
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.send(Intent::Quit);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Mailbox {
    fn run(&self, command: impl Fn() -> Command) {
        let mut control = self.control.lock().unwrap();
        while control.action != Action::Quit {
            control.action = Action::Run;
            control.reset(Link::Starting);
            drop(control);
            let mut command = command();
            let result = self.session(&mut command);
            control = self.control.lock().unwrap();
            if let Err(error) = result {
                let cli = command.get_program().to_string_lossy();
                control.reset(Link::Offline(format!("{error:#} · {cli}")));
                control = self
                    .changed
                    .wait_while(control, |c| c.action == Action::Run)
                    .unwrap();
            }
        }
        control.reset(Link::Exited);
    }

    fn session(&self, command: &mut Command) -> Result<()> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        thread::scope(|scope| {
            let mut tree = ProcessTree::spawn(command).context("无法启动 Gridthumb")?;
            let mut stdin = tree.child.stdin.take().unwrap();
            let stdout = tree.child.stdout.take().unwrap();
            let stderr = tree.child.stderr.take().unwrap();
            let diagnostics = scope.spawn(move || read_diagnostics(stderr));
            scope.spawn(move || self.read_replies(BufReader::new(stdout)));
            let result = self.poll(tree.child.id(), &mut stdin);
            self.control.lock().unwrap().state.link = Link::Stopping;
            let _ = send(&mut stdin, Request::Stop);
            drop(stdin);
            tree.stop();
            let message = diagnostics.join().unwrap_or_default();
            if message.is_empty() {
                result
            } else {
                result.context(message)
            }
        })
    }

    fn read_replies(&self, mut reader: impl BufRead) {
        loop {
            let reply = read_snapshot(&mut reader);
            let mut control = self.control.lock().unwrap();
            let done = reply.is_err() || control.reply.is_some();
            control.reply = Some(if control.reply.is_some() {
                Err(anyhow::anyhow!("服务返回了额外的状态"))
            } else {
                reply
            });
            self.changed.notify_one();
            if done {
                return;
            }
        }
    }

    fn poll(&self, pid: u32, stdin: &mut impl Write) -> Result<()> {
        let mut control = self.control.lock().unwrap();
        control.state.pid = Some(pid);
        let mut pending = false;
        let mut deadline = Instant::now();
        while control.action == Action::Run {
            if let Some(reply) = control.reply.take() {
                let snapshot = reply?;
                ensure!(pending, "服务在请求前返回了状态");
                control.state.link = Link::Connected;
                if snapshot != control.state.snapshot {
                    control.state.snapshot = snapshot;
                }
                pending = false;
                deadline = Instant::now() + POLL;
            }
            let snapshot = &control.state.snapshot;
            let set = control.state.link == Link::Starting
                || control.paused != snapshot.paused
                || control.accepting != snapshot.accepting;
            let wait = deadline.saturating_duration_since(Instant::now());
            if !wait.is_zero() && (pending || !set) {
                control = self.changed.wait_timeout(control, wait).unwrap().0;
                continue;
            }
            ensure!(!pending, "等待服务状态超时");
            let request = if set {
                Request::Set {
                    paused: control.paused,
                    accepting: control.accepting,
                }
            } else {
                Request::State
            };
            drop(control);
            send(stdin, request).context("无法向服务发送请求")?;
            pending = true;
            deadline = Instant::now() + RESPONSE_TIMEOUT;
            control = self.control.lock().unwrap();
        }
        Ok(())
    }
}

fn send(stdin: &mut impl Write, request: Request) -> Result<()> {
    let mut line = serde_json::to_vec(&request)?;
    line.push(b'\n');
    stdin.write_all(&line)?;
    Ok(())
}

fn read_snapshot(reader: &mut impl BufRead) -> Result<Snapshot> {
    let mut line = Vec::new();
    reader.take(4 * 1024 * 1024).read_until(b'\n', &mut line)?;
    ensure!(!line.is_empty(), "服务连接已断开");
    ensure!(line.ends_with(b"\n"), "服务状态过长或不完整");
    serde_json::from_slice(&line).context("服务状态格式错误")
}

fn read_diagnostics(mut stream: impl Read) -> String {
    let mut tail = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = stream.read(&mut buf) {
        tail.extend_from_slice(&buf[..n]);
        tail.drain(..tail.len().saturating_sub(buf.len()));
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

struct ProcessTree {
    child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl ProcessTree {
    #[cfg(windows)]
    fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::{ChildExt, CommandExt},
        };
        use windows_sys::Win32::System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread},
        };

        // Suspend the CLI until it belongs to this private, non-inheritable job.
        // Otherwise a fast listener can escape the job before assignment.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(handle);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let child = command
                .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
                .spawn()?;
            let tree = Self {
                child,
                job: Some(job),
            };
            if AssignProcessToJobObject(handle, tree.child.as_raw_handle()) == 0
                || ResumeThread(tree.child.main_thread_handle().as_raw_handle()) == u32::MAX
            {
                return Err(io::Error::last_os_error());
            }
            Ok(tree)
        }
    }

    #[cfg(unix)]
    fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        Ok(Self {
            child: command.process_group(0).spawn()?,
        })
    }

    fn stop(mut self) {
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline && self.running() {
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    #[cfg(target_os = "macos")]
    fn running(&mut self) -> bool {
        // Hold the leader PID until the group has been signalled in Drop.
        unsafe {
            let mut info = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                self.child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
                && info.si_pid() == 0
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        #[cfg(target_os = "macos")]
        unsafe {
            libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL);
        }
        // Also handles a suspended process if assignment to the job failed.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(service: &Supervisor, ready: impl Fn(&State) -> bool) -> State {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = service.latest();
            if ready(&state) {
                return state;
            }
            assert!(Instant::now() < deadline, "last state: {state:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn missing_cli_exposes_path_and_quit_wins_over_retry() {
        let path = std::env::current_exe().unwrap().join("missing-gridthumb");
        let service = Supervisor::start(path, "ya".into(), 1);
        let offline = wait(
            &service,
            |s| matches!(&s.link, Link::Offline(e) if e.contains("missing-gridthumb")),
        );
        assert!(offline.pid.is_none());
        assert!(offline.snapshot.accepting);
        service.send(Intent::Set {
            paused: true,
            accepting: false,
        });
        assert!(service.latest().snapshot.paused);
        service.send(Intent::Restart);
        service.send(Intent::Quit);
        service.send(Intent::Restart);
        let exited = wait(&service, |s| s.link == Link::Exited);
        assert!(exited.snapshot.paused);
        assert!(!exited.snapshot.accepting);
        assert!(exited.pid.is_none());
    }

    #[cfg(windows)]
    fn powershell(script: &'static str) -> Supervisor {
        Supervisor::launch(move || {
            let mut command = Command::new("powershell.exe");
            command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
            command
        })
    }

    #[cfg(windows)]
    #[test]
    fn restart_initializes_new_child_with_both_gates() {
        let service = powershell(
            r#"
                $ErrorActionPreference = 'Stop'
                while ($line = [Console]::ReadLine()) {
                    $request = $line | ConvertFrom-Json
                    if ($request.cmd -eq 'stop') { break }
                    if ($request.cmd -eq 'set') { $gates = $request }
                    if (!$gates) { throw 'missing initial settings' }
                    [Console]::WriteLine((@{
                        paused=$gates.paused; accepting=$gates.accepting; listening=$true;
                        error=$null; workers=1; capacity=10; jobs=@(); recent=@(); completed=0; failed=0
                    } | ConvertTo-Json -Compress))
                }
            "#,
        );
        let first = wait(&service, |s| s.link == Link::Connected);
        assert!(!first.snapshot.paused && first.snapshot.accepting);
        for (paused, accepting) in [(true, true), (false, false), (true, false)] {
            service.send(Intent::Set { paused, accepting });
            wait(&service, |s| {
                s.link == Link::Connected
                    && (s.snapshot.paused, s.snapshot.accepting) == (paused, accepting)
            });
        }
        service.send(Intent::Restart);
        let next = wait(&service, |s| {
            s.link == Link::Connected && s.pid != first.pid
        });
        assert!(next.snapshot.paused && !next.snapshot.accepting);
        service.send(Intent::Quit);
        assert!(wait(&service, |s| s.link == Link::Exited).pid.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn dropping_a_stuck_service_stops_its_descendant() {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        };

        let service = powershell(
            r#"
            $ErrorActionPreference = 'Stop'
            $null = [Console]::ReadLine()
            $info = New-Object Diagnostics.ProcessStartInfo 'powershell.exe','-NoProfile -Command Start-Sleep 30'
            $info.UseShellExecute = $false
            $info.CreateNoWindow = $true
            $helper = [Diagnostics.Process]::Start($info)
            [Console]::WriteLine((@{
                paused=$false; accepting=$true; listening=$true; error=$null; workers=1;
                capacity=10; jobs=@(); recent=@(); completed=$helper.Id; failed=0
            } | ConvertTo-Json -Compress))
            $helper.WaitForExit()
        "#,
        );
        let state = wait(&service, |s| s.link == Link::Connected);
        let handles = [state.pid.unwrap(), state.snapshot.completed as u32].map(|pid| unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            assert!(!handle.is_null());
            OwnedHandle::from_raw_handle(handle)
        });
        let shutdown = thread::spawn(move || drop(service));
        for handle in handles {
            assert_eq!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 10_000) },
                WAIT_OBJECT_0
            );
        }
        shutdown.join().unwrap();
    }
}
