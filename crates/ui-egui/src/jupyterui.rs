//! Open in JupyterLab (Analyze › Notebook, desktop): starts JupyterLab on this computer with what
//! `rustgis.connect()` needs to reach this app in its environment, and opens a starter notebook in
//! the browser (#1056). It runs the JupyterLab installed here, else one uv fetches; it listens on
//! 127.0.0.1 only, with a token made for the run, and stops when the app closes.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::RustGisApp;

/// The environment variable naming the `jupyter-lab` to run instead of the one on the PATH.
const JUPYTER_ENV: &str = "RUSTGIS_JUPYTER";
/// The starter notebook, and the name it is written under.
const STARTER: &str = include_str!("jupyterui/welcome.ipynb");
const STARTER_NAME: &str = "Welcome to RustGIS.ipynb";
/// How long JupyterLab may take to answer: an installed one, and one uv may have to download.
const STARTS_WITHIN: Duration = Duration::from_secs(90);
const FETCHED_WITHIN: Duration = Duration::from_secs(20 * 60);
/// How often its thread looks at Stop, and whether it answers.
const LOOK: Duration = Duration::from_millis(200);
/// How long it may take to stop its kernels before it is ended.
const STOPS_WITHIN: Duration = Duration::from_secs(3);
/// The last lines of its log kept, for why it ended.
const LOG_LINES: usize = 8;

/// A JupyterLab started here. Dropping it stops it, with its kernels.
pub struct Jupyter {
    shared: Arc<Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Whether the browser was sent to it.
    opened: bool,
}

struct Shared {
    state: Mutex<State>,
    stop: AtomicBool,
    /// Whether a program is started, or about to be: closing the app waits for its end only then.
    runs: AtomicBool,
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    /// Starting, with what it is doing.
    Starting(String),
    /// Answering, at the address that opens the starter notebook (it holds the run's token).
    Running(String),
    /// Ended, with why unless it was stopped.
    Ended(Option<String>),
}

/// The variable that holds the app's token for a notebook's `rustgis.connect()`.
const KEY_ENV: &str = "RUSTGIS_MCP_TOKEN";

/// What a run needs.
struct Launch {
    /// The program and its first arguments; `None` for the one uv fetches.
    program: Option<Vec<String>>,
    /// Where its notebooks are.
    folder: PathBuf,
    /// For its kernels: the app's address and token.
    env: Vec<(&'static str, String)>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// `ui.jupyterLab`: starts JupyterLab, or opens the browser on the one running; with `"stop"`,
/// stops it.
pub fn run(app: &mut RustGisApp, p: &serde_json::Value) -> Result<serde_json::Value, String> {
    let stop = match p.get("stop") {
        None | Some(serde_json::Value::Null) => false,
        Some(v) => v.as_bool().ok_or("stop must be true or false")?,
    };
    if stop {
        // Off the frame, as it waits for the kernels: the thread ends it, and `poll` says so.
        if let Some(j) = &app.jupyter {
            j.shared.stop.store(true, Ordering::Release);
        }
        return Ok(serde_json::Value::Null);
    }
    if let Some(j) = &mut app.jupyter {
        // Running: the next frame opens the browser again. Starting: it opens when it is ready.
        j.opened = false;
        return Ok(serde_json::Value::Null);
    }
    let program = installed().map(|p| vec![p.display().to_string()]);
    let folder = notebooks_folder()?;
    let key = rustgis_assistant::relay::http_token()?;
    let said = if program.is_some() {
        crate::tl!("Starting JupyterLab. It opens in your browser.").to_string()
    } else {
        crate::tl!(
            "JupyterLab isn't installed here, so RustGIS downloads one of its own the first time (about 1 GB on disk). It opens in your browser."
        )
        .to_string()
    };
    // Programs are let in last, and not left so when it can't start.
    let before = app.connect.on;
    let started = crate::connectui::let_in_for_now(app).and_then(|port| {
        let env = vec![("RUSTGIS_MCP_URL", format!("http://127.0.0.1:{port}/mcp")), (KEY_ENV, key)];
        Jupyter::start(Launch { program, folder, env }, app.frame_ctx.clone())
    });
    match started {
        Ok(j) => app.jupyter = Some(j),
        Err(e) => {
            crate::connectui::let_in_as(app, before);
            return Err(e);
        }
    }
    app.session.notify(said, false);
    Ok(serde_json::Value::Null)
}

/// Each frame: opens the browser once JupyterLab answers, and says when it ended.
pub fn poll(app: &mut RustGisApp, ctx: &egui::Context) {
    let Some(j) = &mut app.jupyter else { return };
    let state = lock(&j.shared.state).clone();
    match state {
        State::Starting(_) => {}
        State::Running(url) => {
            if !std::mem::replace(&mut j.opened, true) {
                ctx.open_url(egui::OpenUrl::new_tab(url));
            }
        }
        State::Ended(why) => {
            app.jupyter = None;
            match why {
                Some(why) => app.session.notify(crate::i18n::fmt("JupyterLab stopped: {error}", &[("error", &why)]), true),
                None => app.session.notify(crate::tl!("JupyterLab stopped").to_string(), false),
            }
        }
    }
}

/// What the status bar says of it, and whether it runs (or is starting).
pub fn status(app: &RustGisApp) -> Option<(String, bool)> {
    let j = app.jupyter.as_ref()?;
    match &*lock(&j.shared.state) {
        State::Starting(doing) => Some((doing.clone(), false)),
        State::Running(_) => Some((crate::tl!("JupyterLab").to_string(), true)),
        State::Ended(_) => None,
    }
}

/// The JupyterLab installed here.
fn installed() -> Option<PathBuf> {
    let named = std::env::var_os(JUPYTER_ENV).filter(|p| !p.is_empty()).map(PathBuf::from);
    named.or_else(|| rustgis_assistant::acp::find_program("jupyter-lab"))
}

/// `Documents/RustGIS/Notebooks`, beside the agents' work, with the starter notebook in it.
fn notebooks_folder() -> Result<PathBuf, String> {
    let folder = crate::localagents::documents()?.join("RustGIS").join("Notebooks");
    std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    write_starter(&folder)?;
    Ok(folder)
}

/// Writes the starter notebook unless one is there: the user's changes to it are kept.
fn write_starter(folder: &Path) -> Result<(), String> {
    let path = folder.join(STARTER_NAME);
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => f.write_all(STARTER.as_bytes()).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

impl Jupyter {
    fn start(launch: Launch, ctx: Option<egui::Context>) -> Result<Jupyter, String> {
        let token = rustgis_assistant::relay::random_token()?;
        let doing = crate::tl!("Starting JupyterLab…").to_string();
        let shared =
            Arc::new(Shared { state: Mutex::new(State::Starting(doing)), stop: AtomicBool::new(false), runs: AtomicBool::new(false) });
        let theirs = shared.clone();
        let worker = std::thread::Builder::new()
            .name("rustgis-jupyter".into())
            .spawn(move || {
                let repaint = || {
                    if let Some(ctx) = &ctx {
                        ctx.request_repaint();
                    }
                };
                let key = launch.env.iter().find(|(name, _)| *name == KEY_ENV).map(|(_, key)| key.clone());
                let ended = serve(&theirs, launch, &token, &repaint);
                // Its log holds the run's token, and may hold the app's: neither is said.
                let secrets = [Some(token), key].into_iter().flatten().filter(|secret| !secret.is_empty());
                let why = ended.err().map(|e| secrets.fold(e, |e, secret| e.replace(&secret, "…")));
                *lock(&theirs.state) = State::Ended(why);
                repaint();
            })
            .map_err(|e| crate::i18n::fmt("The system refused a thread to start JupyterLab on ({error})", &[("error", &e.to_string())]))?;
        Ok(Jupyter { shared, worker: Some(worker), opened: false })
    }
}

impl Drop for Jupyter {
    /// Waits for its thread, which ends the program within [`STOPS_WITHIN`]: the app closing (or
    /// the thread already done) is the only one to drop it. Not for a download of uv, which starts
    /// no program once stopped.
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Either this sees that a program is about to start, or its thread sees Stop before that.
        let Some(worker) = self.worker.take().filter(|_| self.shared.runs.load(Ordering::SeqCst)) else { return };
        let asked = Instant::now();
        while !worker.is_finished() && asked.elapsed() < STOPS_WITHIN * 2 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Runs JupyterLab until it ends or is stopped; an error is why it ended by itself.
fn serve(shared: &Shared, launch: Launch, token: &str, repaint: &dyn Fn()) -> Result<(), String> {
    let stopped = || shared.stop.load(Ordering::SeqCst);
    let fetched = launch.program.is_none();
    let mut c = match &launch.program {
        Some(program) => {
            let (program, args) = program.split_first().ok_or("no JupyterLab to run")?;
            let mut c = Command::new(program);
            c.args(args);
            c
        }
        None => {
            *lock(&shared.state) = State::Starting(crate::tl!("Downloading JupyterLab…").to_string());
            repaint();
            fetched_jupyter()?
        }
    };
    shared.runs.store(true, Ordering::SeqCst);
    if stopped() {
        return Ok(());
    }
    // Reads the log to its end, so that a full pipe can't stall it. Without the thread there is no
    // log, only less said if it fails.
    let log = Arc::new(Mutex::new(VecDeque::new()));
    let (pipe, piped) = std::sync::mpsc::sync_channel::<std::process::ChildStderr>(1);
    let kept = log.clone();
    let reader = std::thread::Builder::new().name("rustgis-jupyter-log".into()).spawn(move || {
        if let Ok(err) = piped.recv() {
            keep_last(err, &kept);
        }
    });
    // A port free now; JupyterLab says so and ends when another program took it meanwhile.
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|l| l.local_addr()).map_err(|e| e.to_string())?.port();
    c.arg("--no-browser")
        .arg(format!("--ServerApp.root_dir={}", launch.folder.display()))
        .current_dir(&launch.folder)
        .envs(launch.env)
        // The token isn't an argument, which other users of this computer could list.
        .env("JUPYTER_TOKEN", token)
        .env("JUPYTER_IP", "127.0.0.1")
        .env("JUPYTER_PORT", port.to_string())
        .env("JUPYTER_PORT_RETRIES", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if reader.is_ok() { Stdio::piped() } else { Stdio::null() });
    // A process group of its own, so stopping it stops what it started (Unix).
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, crate::localagents::CREATE_NO_WINDOW);
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    if let Some(err) = child.stderr.take() {
        let _ = pipe.send(err);
    }
    let began = Instant::now();
    let limit = if fetched { FETCHED_WITHIN } else { STARTS_WITHIN };
    let mut running = false;
    loop {
        if stopped() {
            end(&mut child);
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            // Its Shut Down menu ends it well, once it ran.
            if running && status.success() {
                return Ok(());
            }
            std::thread::sleep(LOOK); // The log's last lines.
            let lines: Vec<String> = log.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
            return Err(if lines.is_empty() { status.to_string() } else { lines.join("\n") });
        }
        if !running && answers(port) {
            running = true;
            let file = STARTER_NAME.replace(' ', "%20");
            *lock(&shared.state) = State::Running(format!("http://127.0.0.1:{port}/lab/tree/{file}?token={token}"));
            repaint();
        } else if !running && began.elapsed() > limit {
            end(&mut child);
            return Err(crate::i18n::fmt("it didn't answer within {n} seconds", &[("n", &limit.as_secs().to_string())]));
        }
        std::thread::sleep(LOOK);
    }
}

/// JupyterLab with `rustgis`, run by the uv that prepares plugins' environments (downloaded when
/// there is none), in uv's own cache.
fn fetched_jupyter() -> Result<Command, String> {
    use rustgis_engine::plugins::pyenv;
    let mut c = Command::new(pyenv::uv(&mut |_| {})?);
    for (name, folder) in pyenv::uv_folders()? {
        c.env(name, folder);
    }
    c.env("UV_NO_PROGRESS", "1").env("UV_PYTHON_PREFERENCE", "only-managed");
    // This version of RustGIS or later, which has what the starter notebook calls: without one
    // named, uv would go on using the package it fetched for an earlier RustGIS.
    let package = concat!("rustgis[jupyter,geopandas]>=", env!("CARGO_PKG_VERSION"));
    // `pip`, for a notebook's `%pip install`.
    c.args(["tool", "run", "--python", "3.13", "--with", package, "--with", "pip", "--from", "jupyterlab", "jupyter-lab"]);
    Ok(c)
}

/// Keeps the last [`LOG_LINES`] lines of `from`, each cut to 300 characters.
fn keep_last(from: impl Read, log: &Mutex<VecDeque<String>>) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    // Bounded reads: a line without an end is taken in pieces.
    while (&mut from).take(4096).read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text: String = String::from_utf8_lossy(&line).trim().chars().take(300).collect();
        line.clear();
        if text.is_empty() {
            continue;
        }
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        if log.len() == LOG_LINES {
            log.pop_front();
        }
        log.push_back(text);
    }
}

/// Whether a Jupyter server answers on `port`: its `/api` gives its version without a token.
fn answers(port: u16) -> bool {
    let ask = || -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), LOOK)?;
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        s.set_write_timeout(Some(Duration::from_secs(1)))?;
        s.write_all(format!("GET /api HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())?;
        let mut head = Vec::new();
        s.take(4096).read_to_end(&mut head)?;
        Ok(String::from_utf8_lossy(&head).into_owned())
    };
    ask().is_ok_and(|reply| reply.contains("\"version\""))
}

/// Ends it: asked first on Unix, so that it shuts its kernels down, then with everything it started.
/// A kernel has a process group of its own there, and ends by itself once its server is gone
/// (ipykernel watches for its parent).
fn end(child: &mut Child) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        // Not waited for yet, so the id is still its own; 0 is refused, never this app's group.
        if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
            let _ = kill_process_group(group, Signal::TERM);
            let asked = Instant::now();
            while asked.elapsed() < STOPS_WITHIN {
                if !matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
    #[cfg(windows)]
    {
        let mut kill = Command::new("taskkill");
        std::os::windows::process::CommandExt::creation_flags(&mut kill, crate::localagents::CREATE_NO_WINDOW);
        let _ = kill.args(["/T", "/F", "/PID", &child.id().to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The argument that makes this test binary the fake JupyterLab.
    const FAKE: &str = "rustgis-fake-jupyter";

    /// The fake: answers `/api` on the port it is given, or ends at once with a reason.
    #[test]
    fn fake_jupyter() {
        if !std::env::args().any(|a| a == FAKE) {
            return;
        }
        let var = |name: &str| std::env::var(name).unwrap();
        if var("RUSTGIS_MCP_URL") == "fail" {
            eprintln!("no kernel here, token={} key={}.", var("JUPYTER_TOKEN"), var(KEY_ENV));
            std::process::exit(3);
        }
        let listener = TcpListener::bind((var("JUPYTER_IP").as_str(), var("JUPYTER_PORT").parse::<u16>().unwrap())).unwrap();
        for s in listener.incoming() {
            let mut s = s.unwrap();
            let _ = s.read(&mut [0; 512]);
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"version\": \"2\"}");
        }
    }

    fn started(url: &str) -> Jupyter {
        // `--no-browser` and the folder come after these: `--` keeps the test runner from them.
        let exe = std::env::current_exe().unwrap().display().to_string();
        let program = ["jupyterui::tests::fake_jupyter", FAKE, "--exact", "--nocapture", "--"].map(String::from);
        let program = Some(std::iter::once(exe).chain(program).collect());
        Jupyter::start(
            Launch { program, folder: std::env::temp_dir(), env: vec![("RUSTGIS_MCP_URL", url.into()), (KEY_ENV, "the-apps-own".into())] },
            None,
        )
        .unwrap()
    }

    fn until(j: &Jupyter, what: impl Fn(&State) -> bool) -> State {
        let began = Instant::now();
        loop {
            let state = lock(&j.shared.state).clone();
            if what(&state) {
                return state;
            }
            assert!(began.elapsed() < Duration::from_secs(60), "{state:?}");
            std::thread::sleep(Duration::from_millis(20)); // test-wait: another process
        }
    }

    /// The browser gets an address on this computer once the server answers there, and the
    /// server is gone when the app lets go of it.
    #[test]
    fn jupyterlab_is_opened_once_it_answers_and_stops_with_the_app() {
        let j = started("http://127.0.0.1:1/mcp");
        let State::Running(url) = until(&j, |s| !matches!(s, State::Starting(_))) else { panic!("it runs") };
        let rest = url.strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path) = rest.split_once('/').unwrap();
        assert!(path.starts_with("lab/tree/Welcome%20to%20RustGIS.ipynb?token="), "{path}");
        let port = port.parse().unwrap();
        assert!(answers(port));
        drop(j);
        assert!(!answers(port));
    }

    /// The app closes at once while uv is still being downloaded, and no program starts after it.
    #[test]
    fn closing_waits_for_no_download() {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Starting(String::new())),
            stop: AtomicBool::new(false),
            runs: AtomicBool::new(false),
        });
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let theirs = shared.clone();
        let worker = std::thread::Builder::new().spawn(move || {
            let _ = wait.recv();
            // As after a download: the program can't be found, so starting it would be an error.
            let launch = Launch { program: Some(vec!["no-such-jupyter".into()]), folder: std::env::temp_dir(), env: Vec::new() };
            let ended = serve(&theirs, launch, "", &|| {});
            *lock(&theirs.state) = State::Ended(ended.err());
        });
        let began = Instant::now();
        drop(Jupyter { shared: shared.clone(), worker: Some(worker.unwrap()), opened: false });
        assert!(began.elapsed() < STOPS_WITHIN);
        go.send(()).unwrap();
        while matches!(*lock(&shared.state), State::Starting(_)) {
            std::thread::sleep(Duration::from_millis(5)); // test-wait: another thread
        }
        assert_eq!(*lock(&shared.state), State::Ended(None));
    }

    /// One that ends by itself says why from its log, without the run's token or the app's.
    #[test]
    fn a_jupyterlab_that_fails_says_why() {
        let j = started("fail");
        let State::Ended(Some(why)) = until(&j, |s| matches!(s, State::Ended(_))) else { panic!("it failed") };
        assert!(why.contains("no kernel here, token=… key=…."), "{why}");
    }

    /// The starter is a notebook, and one the user changed is left alone.
    #[test]
    fn the_starter_notebook_is_written_once() {
        let nb: serde_json::Value = serde_json::from_str(STARTER).unwrap();
        assert_eq!(nb["nbformat"], 4);
        assert!(STARTER.contains("rustgis.connect()"));
        let dir = tempfile::tempdir().unwrap();
        write_starter(dir.path()).unwrap();
        let path = dir.path().join(STARTER_NAME);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), STARTER);
        std::fs::write(&path, "mine").unwrap();
        write_starter(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }
}
