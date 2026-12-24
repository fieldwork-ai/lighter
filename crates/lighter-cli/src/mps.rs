//! The PyTorch device's host half: the Mac's own `torch`, in the user's own
//! Python, serving a container's `torch` one operator at a time.
//!
//! Nothing is bundled. The server is a Python module carried in this binary
//! and written out at start; the interpreter is the configured one or the
//! first `python3` on PATH whose torch has MPS. Rosetta is the precedent: use
//! what is on the Mac, and say clearly when it is not there.
//!
//! That Python is not ours, and one that did not answer once kept a machine
//! from booting (#127). So a start waits, and not for long, only to hear
//! whether torch is there. It is loaded while the machine boots, and a
//! container that asks for it sooner waits in the listening socket's queue.

use std::io::{BufRead, BufReader, ErrorKind};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const SERVER: &str = include_str!("../../../guest/torch-mps/host/lighter_mps_host.py");

/// For finding torch, in every Python together. Asking whether a module is
/// there does not load it: 13 to 55 ms on an M5.
const FIND_LIMIT: Duration = Duration::from_secs(5);

/// For loading it, only where it was found: 0.6 s on an M5, and 7 s for a
/// copy it had never loaded. No start waits for this.
const LOAD_LIMIT: Duration = Duration::from_secs(30);

// The host carries tensors through numpy, so a torch without it is not a
// host; the M5's first venv had one.
const FIND: &str = "import importlib.util as u; \
    print(*(m for m in ('torch', 'numpy') if u.find_spec(m)))";

const LOAD: &str = "import torch; print(torch.__version__, torch.backends.mps.is_available())";

/// The server, or the Python that is loading torch to become it.
pub struct Host {
    port: u16,
    running: Arc<Mutex<Running>>,
}

#[derive(Default)]
struct Running {
    /// The machine is stopping: start nothing more.
    stopping: bool,
    child: Option<Child>,
}

/// Kills a Python and whatever it started: `python3` is a shell script under
/// some version managers. Each is started in a process group of its own.
fn kill_group(pid: u32) {
    // SAFETY: a signal to the group we made for this child.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
}

fn late(limit: Duration) -> String {
    format!("did not answer within {}s", limit.as_secs())
}

/// Runs `python -c code` and returns what it printed, or nothing if it
/// failed; an error if it had not finished by `deadline`.
fn ask(python: &Path, code: &str, deadline: Instant) -> std::io::Result<Option<String>> {
    let child = Command::new(python)
        .args(["-c", code])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    let (done, answer) = mpsc::channel();
    // Waited for on a thread, which is left to reap a Python killed below:
    // one the kernel is slow to let go of must not hold this up either.
    std::thread::spawn(move || done.send(child.wait_with_output()));
    match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(out) => {
            let out = out?;
            Ok(out
                .status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
        }
        Err(_) => {
            kill_group(pid);
            Err(ErrorKind::TimedOut.into())
        }
    }
}

/// The Pythons that have torch, the configured one or those on PATH in
/// order, and why each other does not.
fn with_torch(configured: &str, limit: Duration) -> (Vec<PathBuf>, Vec<String>) {
    let candidates: Vec<PathBuf> = if configured.is_empty() {
        std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("python3"))
                    .filter(|p| p.exists())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        vec![PathBuf::from(configured)]
    };
    if candidates.is_empty() {
        return (Vec::new(), vec!["no python3 on PATH".into()]);
    }
    among(candidates, limit)
}

/// Those of `candidates` that have torch, and why each other does not.
fn among(candidates: Vec<PathBuf>, limit: Duration) -> (Vec<PathBuf>, Vec<String>) {
    // All at once, so one that is stuck does not use up the others' time.
    let deadline = Instant::now() + limit;
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = candidates
            .iter()
            .map(|python| scope.spawn(move || ask(python, FIND, deadline)))
            .collect();
        asked
            .into_iter()
            .map(|answer| answer.join().expect("asking does not panic"))
            .collect()
    });
    let (mut found, mut reasons) = (Vec::new(), Vec::new());
    for (python, answer) in candidates.into_iter().zip(answers) {
        let why = match answer {
            Ok(Some(modules)) => match modules.as_str() {
                "torch numpy" => {
                    found.push(python);
                    continue;
                }
                "torch" => "torch without numpy (pip install numpy)".into(),
                _ => "no torch".into(),
            },
            Err(e) if e.kind() == ErrorKind::TimedOut => late(limit),
            _ => "no torch".into(),
        };
        reasons.push(format!("{}: {why}", python.display()));
    }
    (found, reasons)
}

/// A Python whose torch has MPS and that torch's version, or why there is
/// none. For `lighter doctor`; a start loads torch once, in the host.
pub fn find_python(configured: &str) -> Result<(PathBuf, String), String> {
    let (found, mut reasons) = with_torch(configured, FIND_LIMIT);
    let deadline = Instant::now() + LOAD_LIMIT;
    for python in found {
        let why = match ask(&python, LOAD, deadline) {
            Ok(Some(answer)) => match answer.split_once(' ') {
                Some((version, "True")) => return Ok((python, version.to_string())),
                Some((version, _)) => format!("torch {version} without MPS"),
                None => "torch does not load".into(),
            },
            Err(e) if e.kind() == ErrorKind::TimedOut => late(LOAD_LIMIT),
            _ => "torch does not load".into(),
        };
        reasons.push(format!("{}: {why}", python.display()));
    }
    Err(reasons.join("; "))
}

impl Host {
    /// Finds the Pythons that have torch, or says why none does, and starts
    /// the server in the first whose torch has MPS. Returns with the port
    /// open and torch still loading.
    pub fn start(configured: &str, state_dir: &Path) -> Result<Host, String> {
        // Said before it is done, so a start that is waiting says on what.
        tracing::info!("looking for PyTorch in the Mac's Python");
        let (found, reasons) = with_torch(configured, FIND_LIMIT);
        if found.is_empty() {
            return Err(reasons.join("; "));
        }
        Host::load(found, state_dir, LOAD_LIMIT).map_err(|e| e.to_string())
    }

    fn load(pythons: Vec<PathBuf>, state_dir: &Path, limit: Duration) -> std::io::Result<Host> {
        std::fs::create_dir_all(state_dir)?;
        let script = state_dir.join("lighter_mps_host.py");
        std::fs::write(&script, SERVER)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let running = Arc::new(Mutex::new(Running::default()));
        let slot = running.clone();
        std::thread::Builder::new()
            .name("mps-load".into())
            .spawn(move || {
                for python in pythons {
                    let name = python.display();
                    tracing::info!(python = %name, "loading the Mac's PyTorch");
                    match become_server(&python, &script, &listener, &slot, limit) {
                        Ok(torch) => {
                            tracing::info!(python = %name, %torch, port, "pytorch device served by the Mac's torch");
                            return;
                        }
                        Err(_) if slot.lock().is_ok_and(|r| r.stopping) => return,
                        Err(e) => tracing::warn!(python = %name, %e, "the Mac's PyTorch could not be used"),
                    }
                }
                tracing::warn!("no PyTorch on the Mac works; lighter.sh/mps refuses connections this run");
                // The listener goes with this thread: whoever was waiting is
                // turned away, and so is whoever comes later. When a server
                // did start, its copy is the one left, and goes with it.
            })?;
        Ok(Host { port, running })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Starts the server in `python` on `listener`, and returns the version of
/// the torch it loaded once it is serving.
fn become_server(
    python: &Path,
    script: &Path,
    listener: &TcpListener,
    slot: &Mutex<Running>,
    limit: Duration,
) -> std::io::Result<String> {
    let deadline = Instant::now() + limit;
    let fd = listener.as_raw_fd();
    let mut command = Command::new(python);
    command
        .arg(script)
        .arg("--listen-fd")
        .arg(fd.to_string())
        // The host reads stdin and exits at its EOF, which is how it
        // learns the machine is gone when it ends in a way that runs no
        // destructor. Asked for, so a host started by hand from a terminal
        // or the gates behaves as before.
        .arg("--exit-with-parent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0);
    // SAFETY: between fork and exec, one async-signal-safe call that lets
    // this child, and no other, inherit the listener.
    unsafe {
        command.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let stdout = {
        let mut running = slot.lock().expect("not poisoned");
        if running.stopping {
            return Err(ErrorKind::Interrupted.into());
        }
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().expect("piped");
        running.child = Some(child);
        stdout
    };
    let (said, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if said.send(line).is_err() {
                break;
            }
        }
    });
    let failed = loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                if let Some(version) = line.strip_prefix("TORCH ") {
                    return Ok(version.to_string());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                break std::io::Error::new(ErrorKind::TimedOut, late(limit));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break std::io::Error::other("its torch has no MPS, or does not load");
            }
        }
    };
    let child = slot.lock().expect("not poisoned").child.take();
    if let Some(mut child) = child {
        kill_group(child.id());
        // On a thread of its own: see `ask`.
        std::thread::spawn(move || child.wait());
    }
    Err(failed)
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(mut running) = self.running.lock() {
            running.stopping = true;
            // Not waited for: this process is on its way out too.
            if let Some(child) = &running.child {
                kill_group(child.id());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;

    /// A `python3` that does what `script` says.
    fn python(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join("python3");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn alive(pid: &str) -> bool {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Whether the process whose pid is in `file` goes within two seconds.
    fn goes(file: &Path) -> bool {
        let pid = std::fs::read_to_string(file).unwrap();
        (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            !alive(pid.trim())
        })
    }

    #[test]
    fn a_python_that_never_answers_is_given_up_on_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        // Not exec'd: what it started holds its output open too.
        let stuck = python(
            dir.path(),
            &format!("sleep 60 & echo $! > {}\nwait", child.display()),
        );
        let began = Instant::now();
        let (found, why) = with_torch(stuck.to_str().unwrap(), Duration::from_secs(4));
        assert!(began.elapsed() < Duration::from_secs(20));
        assert!(found.is_empty());
        assert!(why[0].ends_with("did not answer within 4s"), "{why:?}");
        assert!(goes(&child));
    }

    #[test]
    fn a_stuck_python_does_not_hide_one_that_answers() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let stuck = python(a.path(), "exec sleep 60");
        let good = python(b.path(), "echo torch numpy");
        let (found, why) = among(vec![stuck, good.clone()], Duration::from_secs(4));
        assert_eq!(found, [good]);
        assert_eq!(why.len(), 1);
    }

    /// Answers one connection with "hi" on the listener it was given.
    const SERVES: &str = r#"exec /usr/bin/python3 -c '
import socket, sys, time
time.sleep(0.5)
s = socket.socket(fileno=int(sys.argv[sys.argv.index("--listen-fd") + 1]))
print("TORCH 2.14.0", flush=True)
s.accept()[0].sendall(b"hi")
sys.stdin.read()' "$@""#;

    #[test]
    fn a_client_waits_for_torch_past_a_python_that_fails_and_one_that_hangs() {
        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let child = dirs[1].path().join("child");
        let pythons = vec![
            python(dirs[0].path(), "exit 2"),
            python(
                dirs[1].path(),
                &format!("sleep 60 & echo $! > {}\nwait", child.display()),
            ),
            python(dirs[2].path(), SERVES),
        ];
        let began = Instant::now();
        let host = Host::load(pythons, dirs[0].path(), Duration::from_secs(5)).unwrap();
        assert!(began.elapsed() < Duration::from_secs(4), "the start waited");
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, host.port())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut said = [0u8; 2];
        client.read_exact(&mut said).unwrap();
        assert_eq!(&said, b"hi");
        assert!(goes(&child));
    }

    #[test]
    fn a_client_is_turned_away_when_no_torch_works() {
        let dir = tempfile::tempdir().unwrap();
        let fails = python(dir.path(), "sleep 1; exit 2");
        let host = Host::load(vec![fails], dir.path(), Duration::from_secs(10)).unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, host.port())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        match client.read(&mut [0u8; 1]) {
            Ok(n) => assert_eq!(n, 0),
            Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionReset),
        }
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, host.port())).is_err());
    }

    #[test]
    fn stopping_ends_a_python_that_is_still_loading() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        let slow = python(
            dir.path(),
            &format!("sleep 60 & echo $! > {}\nwait", child.display()),
        );
        let host = Host::load(vec![slow], dir.path(), Duration::from_secs(30)).unwrap();
        while std::fs::read_to_string(&child).map_or(true, |pid| !pid.ends_with('\n')) {
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(host);
        assert!(goes(&child));
    }

    #[test]
    fn what_a_python_lacks_is_said() {
        let dir = tempfile::tempdir().unwrap();
        for (script, why) in [
            ("echo", "no torch"),
            ("exit 1", "no torch"),
            ("echo torch", "torch without numpy (pip install numpy)"),
        ] {
            let python = python(dir.path(), script);
            let (found, reasons) = with_torch(python.to_str().unwrap(), Duration::from_secs(10));
            assert!(found.is_empty());
            assert_eq!(reasons, [format!("{}: {why}", python.display())]);
        }
    }
}
