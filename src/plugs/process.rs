use command_group::AsyncGroupChild;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::ChildStderr;

/// Drain whatever the python child has already written to stderr without
/// blocking on a healthy worker. Used only on the failure path of the
/// port-line handshake, so a few-KB cap and a short timeout are fine —
/// we just want enough text to surface a traceback to the operator.
const STDERR_DRAIN_CAP_BYTES: usize = 8 * 1024;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

async fn drain_stderr(stderr: ChildStderr) -> String {
    let mut reader = BufReader::new(stderr).take(STDERR_DRAIN_CAP_BYTES as u64);
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, reader.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).trim().to_string()
}

/// Deadline for the child's `NDJSON_PORT:` startup handshake.
///
/// A healthy worker prints the port line within a second of exec — it is
/// the first thing `tp_worker.py` writes, before any framework import or
/// phase work. If the line hasn't arrived by this deadline the child is
/// alive but not executing (an endpoint-protection agent holding the
/// freshly-provisioned interpreter, or a startup environment flooding
/// stderr into the un-drained pipe). Without a deadline this was the
/// only un-timed read in the engine: `initialize()` blocked forever and
/// the operator saw an infinite spinner with no diagnostic. Mirrors the
/// CLI's `PYTHON_STARTUP_STALL` (apps/cli config/timeouts.rs) — this
/// crate can't see that constant, so the value is duplicated on purpose.
const PORT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(90);

/// Outcome of waiting for the child's `NDJSON_PORT:<port>` line.
#[derive(Debug)]
pub(crate) enum PortHandshake {
    Port(u16),
    /// Deadline elapsed with the pipe still open — the child is alive
    /// but never produced its first line of output.
    TimedOut,
    /// The stream ended (child exited) or produced a non-port line;
    /// carries whatever the line was (empty string on clean EOF).
    BadLine(String),
    /// Read failed outright.
    Io(std::io::Error),
}

/// Read one line and classify it. Extracted from `ChildProcess::spawn`
/// so the deadline semantics are unit-testable without spawning real
/// processes: EOF and garbage classify as `BadLine` (crash — the caller
/// surfaces stderr), while an open-but-silent pipe becomes `TimedOut`
/// instead of blocking forever.
pub(crate) async fn read_port_handshake<R>(reader: &mut R, deadline: Duration) -> PortHandshake
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut line = String::new();
    match tokio::time::timeout(deadline, reader.read_line(&mut line)).await {
        Err(_) => PortHandshake::TimedOut,
        Ok(Err(e)) => PortHandshake::Io(e),
        Ok(Ok(_)) => match line
            .trim()
            .strip_prefix("NDJSON_PORT:")
            .and_then(|s| s.parse::<u16>().ok())
        {
            Some(port) => PortHandshake::Port(port),
            None => PortHandshake::BadLine(line.trim().to_string()),
        },
    }
}

/// Read one line from a child's pipe, decoded lossily. `read_line`
/// fails on the first byte that is not UTF-8 (a cp1252 "°C" from a
/// vendor DLL), and a reader that stops there closes the pipe on the
/// child, whose next write then fails. Returns `None` at EOF.
pub(crate) async fn read_line_lossy<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    buf.clear();
    if reader.read_until(b'\n', buf).await? == 0 {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(buf)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    ))
}

#[cfg(unix)]
use nix::sys::signal::{self, Signal};
#[cfg(unix)]
use nix::unistd::Pid;

/// Process groups of the children alive right now, by leader pid.
///
/// `std::process::exit` runs no destructors, so a child owned by a
/// task that is still running when the CLI exits (a signal escalation,
/// a command returning while a run winds down) would outlive it,
/// holding its listen socket and, for a plug, the instrument session.
/// Registered on spawn, removed once the child is observed to have
/// exited or its handle is dropped, and swept by the exit hook.
/// Unix only: on Windows every child is attached to a Job Object with
/// `KILL_ON_JOB_CLOSE`, and the kernel closes that handle on exit.
#[cfg(unix)]
fn live_groups() -> &'static std::sync::Mutex<std::collections::HashSet<u32>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u32>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

pub(crate) fn register_group(id: u32) {
    #[cfg(unix)]
    live_groups()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id);
    #[cfg(not(unix))]
    let _ = id;
}

pub(crate) fn unregister_group(id: u32) {
    #[cfg(unix)]
    live_groups()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    #[cfg(not(unix))]
    let _ = id;
}

/// Put a process group the engine did not spawn (the CLI's kiosk
/// window) under the same exit sweep as the workers and plugs. `id` is
/// the group leader's pid; the caller is responsible for the group
/// existing (`setpgid` / `process_group(0)` at spawn).
pub fn register_external_group(id: u32) {
    register_group(id);
}

/// Undo [`register_external_group`] once the child is known to be
/// gone, so a reused pid never gets a stray SIGKILL at exit.
pub fn unregister_external_group(id: u32) {
    unregister_group(id);
}

/// SIGKILL every registered child process group. Returns how many were
/// still registered. Safe to call from an `atexit` handler.
pub fn kill_all_live_children() -> usize {
    #[cfg(unix)]
    {
        let ids: Vec<u32> = live_groups()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for id in &ids {
            kill_process_group(*id);
        }
        ids.len()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Run [`kill_all_live_children`] when the process exits through
/// `std::process::exit` (libc `exit`, which runs `atexit` handlers).
/// Call once from `main`. Not reached on SIGKILL: the children's own
/// parent watchdogs cover that.
pub fn install_exit_hook() {
    #[cfg(unix)]
    {
        extern "C" fn sweep() {
            kill_all_live_children();
        }
        static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        INSTALLED.get_or_init(|| unsafe {
            nix::libc::atexit(sweep);
        });
    }
}

/// Kill a process group by its PID. Cross-platform.
pub(crate) fn kill_process_group(id: u32) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(id) {
            let _ = signal::kill(Pid::from_raw(-pid), Signal::SIGKILL);
        } else {
            log::debug!("PID {} exceeds i32::MAX, cannot kill process group", id);
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &id.to_string(), "/T", "/F"])
            .output();
    }
}

/// Run `spawn` while no other child is being spawned by this process.
///
/// macOS only. command-group sets the process group with a `pre_exec`
/// closure, which takes std off `posix_spawn` and onto fork+exec. std
/// then reports exec failures through a pipe it opens with `pipe()` and
/// marks close-on-exec in a second call (macOS has no `pipe2`). A sibling
/// forked by another thread between those two calls inherits the write
/// end, and the first `spawn()` blocks until that sibling exits: with
/// long-lived workers started in parallel, ~1 run in 30 stalled until
/// the 120 s readiness deadline. Linux (`pipe2(O_CLOEXEC)`) and Windows
/// (std's own spawn lock) cannot leak the pipe, so they skip the lock.
/// Held for the `spawn()` call only, never while the child starts up.
///
/// A `std` mutex on purpose: `spawn()` is a blocking call that already
/// holds its thread for the fork and exec, and the wait for the lock is
/// as short.
pub(crate) fn spawn_serialized<T>(spawn: impl FnOnce() -> T) -> T {
    #[cfg(target_vendor = "apple")]
    {
        static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        spawn()
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        spawn()
    }
}

/// A managed child process that advertises an NDJSON TCP port on stdout.
#[derive(Debug)]
pub struct ChildProcess {
    pub port: u16,
    pub process: AsyncGroupChild,
    /// Leader pid captured at spawn. `Child::id()` is `None` once the
    /// child has been reaped, which is exactly when the registry entry
    /// has to go.
    group_id: Option<u32>,
}

/// Runs a script as `__main__` through importlib instead of `python
/// script.py`. Python never caches the bytecode of the file it runs
/// directly, so `tp_worker.py` was compiled from source on every worker
/// start (~25 ms); loaded through its file loader, it is compiled once and
/// read from `__pycache__` after that. Everything else is what running
/// the script gives: it is `__main__` (phases reach the worker's
/// functions through `import __main__`), its `if __name__ == "__main__"`
/// block runs, and `sys.argv` and `sys.path[0]` are the same.
///
/// `__spec__` is set back to `None`, as for a script run directly:
/// `multiprocessing` (spawn, forkserver) re-runs a `__main__` without a
/// spec in its children, and skips one whose spec is named `__main__`,
/// which left those children without the worker's functions. The script's
/// directory replaces only the `''` that `-c` puts first: with
/// `-P`/`PYTHONSAFEPATH` or a `._pth` file there is none, and the first
/// entry is then the standard library's zip, which must stay.
const CACHED_LAUNCHER: &str = "import sys, os, importlib.util\n\
p = sys.argv.pop(1)\n\
sys.argv[0] = p\n\
if sys.path and sys.path[0] == '':\n\
\x20   sys.path[0] = os.path.dirname(os.path.abspath(p))\n\
spec = importlib.util.spec_from_file_location('__main__', p)\n\
module = importlib.util.module_from_spec(spec)\n\
module.__spec__ = None\n\
sys.modules['__main__'] = module\n\
spec.loader.exec_module(module)\n";

impl ChildProcess {
    pub async fn spawn(
        python_path: &str,
        script_path: PathBuf,
        args: Vec<String>,
        working_dir: Option<&PathBuf>,
        env_vars: Vec<(String, String)>,
        stderr_handler: Option<Box<dyn FnOnce(ChildStderr) + Send>>,
    ) -> Result<Self, String> {
        Self::spawn_inner(
            python_path,
            vec![script_path.into_os_string()],
            args,
            working_dir,
            env_vars,
            stderr_handler,
        )
        .await
    }

    /// `spawn`, through `CACHED_LAUNCHER` (`tp_worker.py`, `tp_plug.py`).
    pub async fn spawn_cached(
        python_path: &str,
        script_path: PathBuf,
        args: Vec<String>,
        working_dir: Option<&PathBuf>,
        env_vars: Vec<(String, String)>,
        stderr_handler: Option<Box<dyn FnOnce(ChildStderr) + Send>>,
    ) -> Result<Self, String> {
        Self::spawn_inner(
            python_path,
            vec![
                "-c".into(),
                CACHED_LAUNCHER.into(),
                script_path.into_os_string(),
            ],
            args,
            working_dir,
            env_vars,
            stderr_handler,
        )
        .await
    }

    async fn spawn_inner(
        python_path: &str,
        leading: Vec<std::ffi::OsString>,
        args: Vec<String>,
        working_dir: Option<&PathBuf>,
        env_vars: Vec<(String, String)>,
        stderr_handler: Option<Box<dyn FnOnce(ChildStderr) + Send>>,
    ) -> Result<Self, String> {
        let mut cmd = crate::worker::runtime::python::PythonCommandBuilder::new(python_path)
            .unbuffered()
            .with_stdio(Stdio::null(), Stdio::piped(), Stdio::piped());
        for arg in leading {
            cmd = cmd.arg(arg);
        }

        for arg in args {
            cmd = cmd.arg(&arg);
        }

        for (key, value) in env_vars {
            cmd = cmd.env(&key, &value);
        }

        if let Some(dir) = working_dir {
            cmd = cmd.working_dir(dir);
        }

        let mut process = match cmd.spawn() {
            Ok(p) => p,
            Err(e) => {
                // Replace the generic `os error 5` / `os error 13` text
                // with an actionable diagnostic when we can name the
                // cause (missing exec bit, broken symlink, dir-not-
                // file, Windows AV/EDR refusal).
                let diag =
                    crate::path_utils::diagnose_interpreter(std::path::Path::new(python_path));
                return Err(match diag {
                    Some(d) => format!("Cannot start {python_path}: {e}: {d}"),
                    None => format!("Cannot start {python_path}: {e}"),
                });
            }
        };

        let kill_on_err = |mut p: AsyncGroupChild| {
            if let Some(id) = p.inner().id() {
                kill_process_group(id);
            }
        };

        let stdout = match process.inner().stdout.take() {
            Some(s) => s,
            None => {
                kill_on_err(process);
                return Err("Failed to get stdout from process".to_string());
            }
        };

        // Hold stderr locally until the port line is read. Handing it to
        // the stderr_handler (which logs via the `log` crate) before the
        // handshake means a python crash on startup writes its traceback
        // to a logger that may not be configured (CLI never installs a
        // log impl), and the user sees "Invalid port line from process: "
        // with no diagnostic. Read stderr inline on failure so the
        // traceback is embedded in the returned error.
        let mut stderr = process.inner().stderr.take();

        let mut stdout_reader = BufReader::new(stdout);
        match read_port_handshake(&mut stdout_reader, PORT_HANDSHAKE_TIMEOUT).await {
            PortHandshake::Port(port) => {
                if let (Some(stderr_handle), Some(handler)) = (stderr.take(), stderr_handler) {
                    handler(stderr_handle);
                }
                let group_id = process.inner().id();
                if let Some(id) = group_id {
                    register_group(id);
                }
                Ok(Self {
                    port,
                    process,
                    group_id,
                })
            }
            failure => {
                // Drain stderr BEFORE killing: on the timeout path the
                // child is still alive, and if it's wedged writing into
                // the full stderr pipe (nobody read it during the
                // handshake), this drain both captures the diagnostic
                // and is the only way to see what flooded. The 500ms/8KB
                // cap keeps a silent child from stalling the error path.
                let stderr_text = match stderr.take() {
                    Some(s) => drain_stderr(s).await,
                    None => String::new(),
                };
                kill_on_err(process);
                let prefix = match failure {
                    PortHandshake::TimedOut => format!(
                        "Python silent for {}s at startup; likely blocked by antivirus or EDR: \
                         run `{} -c \"print('ok')\"` to confirm, then allowlist it",
                        PORT_HANDSHAKE_TIMEOUT.as_secs(),
                        python_path,
                    ),
                    PortHandshake::Io(e) => format!("Cannot read Python startup port: {}", e),
                    PortHandshake::BadLine(line) => {
                        format!("Invalid Python startup output {:?}: expected a port", line)
                    }
                    PortHandshake::Port(_) => unreachable!("success handled above"),
                };
                if stderr_text.is_empty() {
                    Err(prefix)
                } else {
                    Err(format!("{prefix}\nPython stderr:\n{stderr_text}"))
                }
            }
        }
    }

    /// Graceful shutdown: SIGTERM the process group, wait for it to exit,
    /// SIGKILL it after `timeout_secs`.
    ///
    /// Windows has no SIGTERM to send and `tp_worker.py` no shutdown
    /// request: nothing would make the worker exit, so waiting only
    /// delays the kill. It is killed at once, which is what SIGTERM does
    /// to it on unix (it installs no handler).
    pub async fn graceful_shutdown_signal(&mut self, timeout_secs: u64) -> Result<(), String> {
        #[cfg(not(unix))]
        {
            let _ = timeout_secs;
            if let Err(e) = self.force_kill().await {
                log::debug!("{e}");
            }
            Ok(())
        }
        #[cfg(unix)]
        {
            if let Some(id) = self.process.inner().id() {
                if let Ok(pid) = i32::try_from(id) {
                    let _ = signal::kill(Pid::from_raw(-pid), Signal::SIGTERM);
                }
            }
            self.wait_or_kill(Duration::from_secs(timeout_secs)).await;
            Ok(())
        }
    }

    /// Graceful shutdown - sends a custom RPC-like shutdown, waits for exit, kills if needed.
    pub async fn graceful_shutdown<F, Fut>(
        &mut self,
        shutdown_fn: F,
        timeout_secs: u64,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        shutdown_fn().await.ok();
        self.wait_or_kill(Duration::from_secs(timeout_secs)).await;
        Ok(())
    }

    /// Wait for the child to exit, up to `max_wait`, then kill its group.
    /// Woken by the exit itself, not polled: a worker exits in about 1 ms,
    /// and the next run waits for this teardown.
    async fn wait_or_kill(&mut self, max_wait: Duration) {
        match tokio::time::timeout(max_wait, self.process.wait()).await {
            Ok(Ok(_status)) => {
                self.forget_group();
                return;
            }
            Ok(Err(e)) => log::debug!("Error waiting for process: {}", e),
            Err(_) => log::debug!(
                "Process did not exit after {:.1}s, killing process group",
                max_wait.as_secs_f32()
            ),
        }

        if let Err(e) = self.process.kill().await {
            log::debug!("Failed to kill process group: {}", e);
        }

        let _ = tokio::time::timeout(Duration::from_millis(500), self.process.wait()).await;
    }

    /// Force kill - immediately kills the process group
    pub async fn force_kill(&mut self) -> Result<(), String> {
        self.process
            .kill()
            .await
            .map_err(|e| format!("Failed to kill process: {}", e))?;
        if tokio::time::timeout(Duration::from_millis(500), self.process.wait())
            .await
            .is_ok()
        {
            self.forget_group();
        }
        Ok(())
    }

    /// The child is known to have exited: drop it from the live
    /// registry so a later sweep cannot hit a recycled pid.
    fn forget_group(&self) {
        if let Some(id) = self.group_id {
            unregister_group(id);
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        // Unix: `command_group` ignores `kill_on_drop` (it only feeds
        // the Windows Job Object), so nothing else kills the child.
        // SIGKILL to the negative pid takes the whole group, the
        // child's own children included. Skipped once the child has
        // been reaped (`id()` is `None`): the pid may be reused.
        //
        // Windows: `command_group`'s Job Object is configured with
        // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Dropping the inner
        // `AsyncGroupChild` closes the job handle, which atomically
        // terminates every process attached to it. An additional
        // `taskkill /PID <id> /T /F` here is redundant and, worse, can
        // hit a recycled PID — Windows reuses PIDs aggressively, and
        // the brief window between job-close and our explicit kill is
        // enough that we may terminate an unrelated process.
        #[cfg(unix)]
        if let Some(id) = self.process.inner().id() {
            kill_process_group(id);
        }
        self.forget_group();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    // These drive `read_port_handshake` over in-memory duplex pipes on
    // tokio's paused clock, so the 90s-class deadlines elapse in virtual
    // time and the tests are instant. The invariant under test: a child
    // that crashes or prints garbage classifies as `BadLine` (diagnosable
    // crash), while a child that stays alive without ever writing — the
    // shape that used to hang `initialize()` forever — becomes `TimedOut`.

    /// An interpreter that runs, or `None` (the test is skipped). `python`
    /// first on Windows: there `python3` can be the Store alias.
    fn python() -> Option<String> {
        let candidates: &[&str] = if cfg!(windows) {
            &["python", "python3"]
        } else {
            &["python3", "python"]
        };
        candidates.iter().find_map(|c| {
            let out = std::process::Command::new(c)
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
                .ok()?;
            let path = String::from_utf8(out.stdout).ok()?.trim().to_string();
            (out.status.success() && !path.is_empty()).then_some(path)
        })
    }

    /// A child that announces a port and then sleeps for a minute, the
    /// way an idle worker waits in `accept()`. `prelude` runs first.
    fn sleeper(dir: &std::path::Path, prelude: &str) -> PathBuf {
        let script = dir.join("sleeper.py");
        std::fs::write(
            &script,
            format!("{prelude}\nimport time\nprint('NDJSON_PORT:1', flush=True)\ntime.sleep(60)\n"),
        )
        .unwrap();
        script
    }

    async fn spawn_sleeper(python: &str, script: &std::path::Path) -> ChildProcess {
        ChildProcess::spawn(
            python,
            script.to_path_buf(),
            Vec::new(),
            None,
            Vec::new(),
            None,
        )
        .await
        .expect("sleeper starts")
    }

    /// `spawn_cached` runs the script as running it directly would: as
    /// `__main__`, with the same `sys.argv` and `sys.path[0]`. And it
    /// leaves its bytecode in `__pycache__`, which is the point of it.
    #[tokio::test]
    async fn spawn_cached_runs_the_script_as_main_and_caches_its_bytecode() {
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("svc.1234abcd.py");
        let report = dir.path().join("report.json");
        std::fs::write(
            &script,
            format!(
                "import json, sys, time, multiprocessing\n\
                 import __main__\n\
                 def double(x):\n\
                 \x20   return 2 * x\n\
                 def main():\n\
                 \x20   with multiprocessing.get_context('spawn').Pool(1) as pool:\n\
                 \x20       spawned = pool.map(double, [21])\n\
                 \x20   with open({report:?}, 'w') as f:\n\
                 \x20       json.dump({{'argv0': sys.argv[0], 'argv': sys.argv[1:], 'path0': sys.path[0],\n\
                 \x20                  'main_is_me': getattr(__main__, 'main', None) is main,\n\
                 \x20                  'spawned': spawned}}, f)\n\
                 \x20   print('NDJSON_PORT:1', flush=True)\n\
                 \x20   time.sleep(60)\n\
                 if __name__ == '__main__':\n\
                 \x20   main()\n",
                report = report.to_string_lossy()
            ),
        )
        .unwrap();
        let mut child = ChildProcess::spawn_cached(
            &python,
            script.clone(),
            vec!["--flag".to_string(), "value".to_string()],
            None,
            Vec::new(),
            None,
        )
        .await
        .expect("service starts");
        let seen: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let _ = child.graceful_shutdown_signal(2).await;
        assert_eq!(seen["argv"], serde_json::json!(["--flag", "value"]));
        assert_eq!(seen["argv0"], serde_json::json!(script.to_string_lossy()));
        assert_eq!(seen["main_is_me"], serde_json::json!(true), "{seen}");
        // A `spawn` child re-runs a spec-less `__main__` and finds its
        // functions; with a spec named `__main__` it skipped that and
        // the pool hung on a function it could not unpickle.
        assert_eq!(seen["spawned"], serde_json::json!([42]), "{seen}");
        assert_eq!(
            std::path::Path::new(seen["path0"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            dir.path().canonicalize().unwrap()
        );
        let cached = std::fs::read_dir(dir.path().join("__pycache__"))
            .map(|d| {
                d.filter_map(Result::ok)
                    .any(|e| e.file_name().to_string_lossy().starts_with("svc.1234abcd."))
            })
            .unwrap_or(false);
        assert!(cached, "no bytecode cached for the script");
    }

    /// Under `PYTHONSAFEPATH` (or `-P`, or a `._pth` file) running a
    /// script adds no directory to `sys.path`, and `sys.path[0]` is the
    /// standard library's zip, which an embeddable Python imports from.
    /// The launcher must leave it in place.
    #[tokio::test]
    async fn spawn_cached_keeps_sys_path_under_safe_path() {
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("svc.py");
        let report = dir.path().join("report.json");
        std::fs::write(
            &script,
            format!(
                "import json, sys, time\n\
                 with open({report:?}, 'w') as f:\n\
                 \x20   json.dump(sys.path, f)\n\
                 print('NDJSON_PORT:1', flush=True)\n\
                 time.sleep(60)\n",
                report = report.to_string_lossy()
            ),
        )
        .unwrap();
        let direct = std::process::Command::new(&python)
            .args(["-c", "import json, sys; print(json.dumps(sys.path))"])
            .env("PYTHONSAFEPATH", "1")
            .output()
            .unwrap();
        let expected: serde_json::Value = serde_json::from_slice(&direct.stdout).unwrap();
        let mut child = ChildProcess::spawn_cached(
            &python,
            script,
            Vec::new(),
            None,
            vec![("PYTHONSAFEPATH".to_string(), "1".to_string())],
            None,
        )
        .await
        .expect("service starts");
        let seen: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let _ = child.graceful_shutdown_signal(2).await;
        assert_eq!(seen, expected);
    }

    #[tokio::test]
    async fn graceful_shutdown_returns_as_soon_as_the_child_exits() {
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = sleeper(dir.path(), "");
        // Unix: SIGTERM ends the child at once. Windows: killed directly,
        // where it used to wait out the caller's 1 s timeout every run.
        let bound = if cfg!(unix) {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(500)
        };
        for _ in 0..3 {
            let mut child = spawn_sleeper(&python, &script).await;
            let started = std::time::Instant::now();
            child.graceful_shutdown_signal(5).await.unwrap();
            let took = started.elapsed();
            assert!(took < bound, "graceful shutdown took {took:?}");
            assert!(
                child.process.try_wait().unwrap().is_some(),
                "child still running"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_shutdown_kills_a_child_that_ignores_sigterm() {
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = sleeper(
            dir.path(),
            "import signal\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)",
        );
        let mut child = spawn_sleeper(&python, &script).await;
        let started = std::time::Instant::now();
        child.graceful_shutdown_signal(1).await.unwrap();
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(1) && took < Duration::from_secs(3),
            "killed after {took:?}"
        );
        assert!(
            child.process.try_wait().unwrap().is_some(),
            "child survived the kill"
        );
    }

    #[tokio::test]
    async fn graceful_shutdown_with_a_request_returns_as_soon_as_the_child_exits() {
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = sleeper(dir.path(), "");
        let mut child = spawn_sleeper(&python, &script).await;
        let id = child.process.inner().id().unwrap();
        let started = std::time::Instant::now();
        // The request a plug service gets, standing in for its Shutdown RPC.
        child
            .graceful_shutdown(
                || async move {
                    kill_process_group(id);
                    Ok(())
                },
                3,
            )
            .await
            .unwrap();
        // Windows kills through `taskkill`, a process of its own. Both
        // bounds stay under the 3 s the shutdown would otherwise wait.
        let bound = if cfg!(unix) {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        let took = started.elapsed();
        assert!(took < bound, "graceful shutdown took {took:?}");
    }

    /// The macOS spawn stall: a `spawn()` held until a long-lived sibling,
    /// forked by another thread at the same moment, exited. Spawns 8
    /// children at once, `rounds` times, keeps them all alive until the
    /// round is over, and times `spawn()` alone (not the interpreter's
    /// startup).
    #[cfg(unix)]
    async fn spawn_in_parallel(rounds: usize) {
        use crate::worker::runtime::python::PythonCommandBuilder;
        let Some(python) = python() else {
            eprintln!("skipping: no python");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = sleeper(dir.path(), "");
        for round in 0..rounds {
            let spawns: Vec<_> = (0..8)
                .map(|_| {
                    let (python, script) = (python.clone(), script.clone());
                    tokio::spawn(async move {
                        let started = std::time::Instant::now();
                        let child = PythonCommandBuilder::new(&python)
                            .with_stdio(Stdio::null(), Stdio::null(), Stdio::null())
                            .arg(&script)
                            .spawn()
                            .expect("spawn");
                        (started.elapsed(), child)
                    })
                })
                .collect();
            let mut alive = Vec::new();
            for spawn in spawns {
                let (took, child) = spawn.await.unwrap();
                assert!(
                    took < Duration::from_secs(1),
                    "round {round}: spawn() blocked for {took:?}"
                );
                alive.push(child);
            }
            // Unix ignores `kill_on_drop`: the group is killed here.
            for mut child in alive {
                let _ = child.kill().await;
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn spawns_in_parallel_do_not_wait_for_each_other() {
        spawn_in_parallel(20).await;
    }

    /// The same, long enough to catch the race on a Mac (about 1 run in
    /// 30 stalled). Run by hand there:
    /// `cargo test spawn_in_parallel_soak -- --ignored`.
    #[cfg(target_vendor = "apple")]
    #[ignore]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn spawn_in_parallel_soak() {
        spawn_in_parallel(200).await;
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_parses_port_line() {
        let (mut client, server) = tokio::io::duplex(256);
        client.write_all(b"NDJSON_PORT:4321\n").await.unwrap();
        let mut reader = BufReader::new(server);
        match read_port_handshake(&mut reader, Duration::from_secs(90)).await {
            PortHandshake::Port(4321) => {}
            other => panic!("expected Port(4321), got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_classifies_clean_eof_as_bad_line() {
        let (client, server) = tokio::io::duplex(256);
        drop(client); // child exited without writing anything
        let mut reader = BufReader::new(server);
        match read_port_handshake(&mut reader, Duration::from_secs(90)).await {
            PortHandshake::BadLine(line) => assert_eq!(line, ""),
            other => panic!("expected BadLine(\"\"), got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_classifies_garbage_as_bad_line() {
        let (mut client, server) = tokio::io::duplex(256);
        client
            .write_all(b"Traceback (most recent call last):\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(server);
        match read_port_handshake(&mut reader, Duration::from_secs(90)).await {
            PortHandshake::BadLine(line) => assert!(line.starts_with("Traceback")),
            other => panic!("expected BadLine(traceback), got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_times_out_on_alive_but_silent_child() {
        // Writer stays alive (held, not dropped) but never writes — the
        // exact shape of the field hang. Must resolve as TimedOut, not
        // block forever.
        let (_client, server) = tokio::io::duplex(256);
        let mut reader = BufReader::new(server);
        match read_port_handshake(&mut reader, Duration::from_secs(90)).await {
            PortHandshake::TimedOut => {}
            other => panic!("expected TimedOut, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_accepts_slow_but_in_time_port_line() {
        // Port arrives late but inside the deadline: must succeed, never
        // false-timeout a slow-starting interpreter.
        let (mut client, server) = tokio::io::duplex(256);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            client.write_all(b"NDJSON_PORT:9\n").await.unwrap();
            // Keep the writer alive so EOF doesn't race the read.
            std::future::pending::<()>().await;
        });
        let mut reader = BufReader::new(server);
        match read_port_handshake(&mut reader, Duration::from_secs(90)).await {
            PortHandshake::Port(9) => {}
            other => panic!("expected Port(9), got {other:?}"),
        }
    }
}
