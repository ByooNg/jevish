#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tungstenite::Message;

const TEST_IO_TIMEOUT: Duration = Duration::from_secs(5);

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn shared_browser_cli_exposes_owned_tab_operations() {
    let output = cli(&["browser", "--help"]);
    assert!(
        output.status.success(),
        "owned-tab browser commands must be available: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["serve", "create", "list", "adapter", "close", "stop"] {
        assert!(help.contains(command), "missing browser command: {command}");
    }
}

#[test]
fn shared_browser_can_read_chrome_metadata_without_a_private_url_argument() {
    let output = cli(&["browser", "serve", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--endpoint-file"), "{help}");
}

#[test]
fn shared_browser_server_requires_explicit_capacity_and_exit_policy() {
    let output = cli(&[
        "browser",
        "serve",
        "--endpoint",
        "ws://127.0.0.1:1/devtools/browser/fixture",
        "--socket",
        "/unused/browser.sock",
    ]);
    assert!(!output.status.success());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("--max-tabs"), "{diagnostic}");
    assert!(diagnostic.contains("--on-exit"), "{diagnostic}");
}

struct SnapshotGate {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

#[derive(Default)]
struct WireState {
    creates: AtomicUsize,
    effects: AtomicUsize,
    closes: AtomicUsize,
    browser_quits: AtomicUsize,
    browser_pid_file: Mutex<Option<PathBuf>>,
    foreign_command_line: Mutex<Option<String>>,
    reject_create: AtomicBool,
    close_after_navigation: AtomicBool,
    withhold_navigation_reply: AtomicBool,
    reject_snapshot: AtomicBool,
    navigate_during_snapshot: AtomicBool,
    script_clicks: AtomicUsize,
    mouse_releases: AtomicUsize,
    click_intercepted: AtomicBool,
    lose_mouse_press_reply: AtomicBool,
    withhold_mouse_release_reply: AtomicBool,
    mouse_presses: AtomicUsize,
    focus_emulations: AtomicUsize,
    foreground_activations: AtomicUsize,
    snapshot_gate: Mutex<Option<Arc<SnapshotGate>>>,
    handshake_gate: Mutex<Option<Arc<SnapshotGate>>>,
    create_reply_gate: Mutex<Option<Arc<SnapshotGate>>>,
}

struct FakeChrome {
    address: std::net::SocketAddr,
    state: Arc<WireState>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl FakeChrome {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let state = Arc::new(WireState::default());
        let shared = state.clone();
        let accept = thread::spawn(move || {
            let mut connections = Vec::new();
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let stream = stream.unwrap();
                let state = shared.clone();
                connections.push(thread::spawn(move || fake_connection(stream, state)));
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self {
            address,
            state,
            stop,
            accept: Some(accept),
        }
    }

    fn endpoint(&self) -> String {
        format!("ws://{}/devtools/browser/fixture", self.address)
    }
}

impl Drop for FakeChrome {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        self.accept.take().unwrap().join().unwrap();
    }
}

fn fixture_browser_pid(state: &WireState) -> u32 {
    let path = state.browser_pid_file.lock().unwrap().clone().unwrap();
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn fake_connection(stream: TcpStream, state: Arc<WireState>) {
    // A missing navigation receipt must leave the fake connection alive beyond
    // the driver's response deadline so fresh observation is actually exercised.
    const MISSING_RECEIPT_SERVER_GUARD: Duration = Duration::from_secs(15);
    let read_guard = if state.withhold_navigation_reply.load(Ordering::SeqCst)
        || state.withhold_mouse_release_reply.load(Ordering::SeqCst)
    {
        MISSING_RECEIPT_SERVER_GUARD
    } else {
        TEST_IO_TIMEOUT
    };
    stream.set_read_timeout(Some(read_guard)).unwrap();
    stream.set_write_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
    let gate = state.handshake_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        gate.release
            .lock()
            .unwrap()
            .recv_timeout(TEST_IO_TIMEOUT)
            .unwrap();
    }
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    let mut target = String::new();
    let mut revision = "revision-1";
    let mut focus_emulated = false;
    while let Ok(message) = socket.read() {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        let method = request["method"].as_str().unwrap();
        let mut response = json!({"id": request["id"], "result": {}});
        if let Some(session) = request.get("sessionId") {
            response["sessionId"] = session.clone();
        }
        match method {
            "Target.createTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["url"], "about:blank");
                assert_eq!(request["params"]["background"], true);
                let number = state.creates.fetch_add(1, Ordering::SeqCst);
                if state.reject_create.load(Ordering::SeqCst) {
                    response = json!({"id": request["id"], "error": {"code": -1, "message": "fixture rejection"}});
                } else {
                    target = format!("target-{number}");
                    response["result"] = json!({"targetId": target});
                }
                let gate = state.create_reply_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.entered.send(()).unwrap();
                    gate.release.lock().unwrap().recv().unwrap();
                }
            }
            "Target.attachToTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["targetId"], target);
                assert_eq!(request["params"]["flatten"], true);
                response["result"] = json!({"sessionId": format!("session-{target}")});
            }
            "Target.activateTarget" => {
                state.foreground_activations.fetch_add(1, Ordering::SeqCst);
            }
            "Target.closeTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["targetId"], target);
                state.closes.fetch_add(1, Ordering::SeqCst);
                response["result"] = json!({"success": true});
            }
            "SystemInfo.getProcessInfo" => {
                assert!(request.get("sessionId").is_none());
                response["result"] = json!({"processInfo": [
                    {"type": "renderer", "id": 1, "cpuTime": 0.0},
                    {"type": "browser", "id": fixture_browser_pid(&state), "cpuTime": 0.0},
                ]});
            }
            "SystemInfo.getInfo" => {
                assert!(request.get("sessionId").is_none());
                let foreign = state.foreign_command_line.lock().unwrap().clone();
                let command_line = foreign.unwrap_or_else(|| {
                    let pid_file = state.browser_pid_file.lock().unwrap().clone().unwrap();
                    let args = std::fs::read_to_string(pid_file.with_file_name("fixture-args"));
                    format!(
                        "/fixture/browser {}",
                        args.unwrap().lines().collect::<Vec<_>>().join(" ")
                    )
                });
                response["result"] = json!({"commandLine": command_line});
            }
            "Browser.close" => {
                assert!(request.get("sessionId").is_none());
                state.browser_quits.fetch_add(1, Ordering::SeqCst);
                let pid = fixture_browser_pid(&state).to_string();
                assert!(Command::new("kill").arg(pid).status().unwrap().success());
            }
            _ => {
                assert_eq!(
                    request["sessionId"],
                    format!("session-{target}"),
                    "wrong scope for {method}"
                );
                match method {
                    "Emulation.setFocusEmulationEnabled" => {
                        assert_eq!(request["params"]["enabled"], true);
                        focus_emulated = true;
                        state.focus_emulations.fetch_add(1, Ordering::SeqCst);
                    }
                    "Page.bringToFront" => {
                        state.foreground_activations.fetch_add(1, Ordering::SeqCst);
                    }
                    "Page.getFrameTree" => {
                        response["result"] = json!({"frameTree": {"frame": {"id": target, "loaderId": revision, "url": "about:blank"}}})
                    }
                    "Runtime.evaluate" => {
                        response["result"] = json!({"result": {"value": "Fixture"}})
                    }
                    "Accessibility.getFullAXTree" => {
                        let gate = state.snapshot_gate.lock().unwrap().clone();
                        if let Some(gate) = gate {
                            gate.entered.send(()).unwrap();
                            gate.release
                                .lock()
                                .unwrap()
                                .recv_timeout(TEST_IO_TIMEOUT)
                                .unwrap();
                        }
                        if state.navigate_during_snapshot.swap(false, Ordering::SeqCst) {
                            revision = "revision-2";
                        }
                        if state.reject_snapshot.load(Ordering::SeqCst) {
                            response["error"] =
                                json!({"code": -1, "message": "fixture snapshot unavailable"});
                        } else {
                            response["result"] = json!({"nodes": []});
                        }
                    }
                    "DOM.resolveNode" => {
                        response["result"] = json!({"object":{"objectId":"fixture-object"}});
                    }
                    "Runtime.callFunctionOn" => {
                        let function = request["params"]["functionDeclaration"].as_str().unwrap();
                        let value = if function.starts_with("function(x,y)") {
                            json!(!state.click_intercepted.load(Ordering::SeqCst))
                        } else if function.contains("getBoundingClientRect") {
                            json!({"x":20.0,"y":20.0,"visible":true})
                        } else if function.contains("getAttribute") {
                            json!({"name":"Fixture action","visible":true,"enabled":true})
                        } else {
                            if function.contains("this.click()") {
                                state.script_clicks.fetch_add(1, Ordering::SeqCst);
                            }
                            json!(true)
                        };
                        response["result"] = json!({"result":{"value":value}});
                    }
                    "Input.dispatchMouseEvent" => {
                        match request["params"]["type"].as_str().unwrap() {
                            "mousePressed" => {
                                assert!(
                                    focus_emulated,
                                    "owned tabs need local focus before pointer input"
                                );
                                state.mouse_presses.fetch_add(1, Ordering::SeqCst);
                                if state.lose_mouse_press_reply.load(Ordering::SeqCst) {
                                    let _ = socket.close(None);
                                    return;
                                }
                            }
                            "mouseReleased" => {
                                state.mouse_releases.fetch_add(1, Ordering::SeqCst);
                                if state.withhold_mouse_release_reply.load(Ordering::SeqCst) {
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }
                    "Input.dispatchKeyEvent" | "Page.navigate" => {
                        state.effects.fetch_add(1, Ordering::SeqCst);
                        if method == "Page.navigate"
                            && state.withhold_navigation_reply.load(Ordering::SeqCst)
                        {
                            continue;
                        }
                        if method == "Page.navigate"
                            && state.close_after_navigation.load(Ordering::SeqCst)
                        {
                            let _ = socket.close(None);
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
        if socket
            .send(Message::Text(response.to_string().into()))
            .is_err()
        {
            break;
        }
    }
}

struct Broker {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Broker {
    fn start(chrome: &FakeChrome, capacity: usize, on_exit: &str) -> Self {
        Self::launch(&["--endpoint", &chrome.endpoint()], capacity, on_exit).unwrap_or_else(
            |diagnostic| panic!("shared browser server did not start: {diagnostic}"),
        )
    }

    /// Start a broker on the given browser source, or return its diagnostic.
    fn launch(source: &[&str], capacity: usize, on_exit: &str) -> Result<Self, String> {
        Self::launch_at_home(None, source, capacity, on_exit)
    }

    fn launch_at_home(
        home: Option<&std::path::Path>,
        source: &[&str],
        capacity: usize,
        on_exit: &str,
    ) -> Result<Self, String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("browser.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_jevish"));
        if let Some(home) = home {
            command.env("HOME", home);
        }
        let mut child = command
            .args(["browser", "serve"])
            .args(source)
            .arg("--socket")
            .arg(&socket)
            .args(["--max-tabs", &capacity.to_string(), "--on-exit", on_exit])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        let n = BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        if n == 0 {
            let output = child.wait_with_output().unwrap();
            assert!(!output.status.success());
            assert!(!socket.exists(), "a failed start must not leave its socket");
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        assert_eq!(
            serde_json::from_str::<Value>(&ready).unwrap()["kind"],
            "ready"
        );
        Ok(Self {
            child,
            socket,
            _dir: dir,
        })
    }

    fn command(&self, command: &str, owner: &str, tab: Option<&str>) -> std::process::Output {
        let mut args = vec![
            "browser",
            command,
            "--socket",
            self.socket.to_str().unwrap(),
            "--owner",
            owner,
        ];
        if let Some(tab) = tab {
            args.extend(["--tab-id", tab]);
        }
        cli(&args)
    }

    fn create(&self, owner: &str) -> String {
        let output = self.command("create", owner, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["tab_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn adapter(&self, owner: &str, tab: &str, request: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_jevish"))
            .args([
                "browser",
                "adapter",
                "--socket",
                self.socket.to_str().unwrap(),
                "--owner",
                owner,
                "--tab-id",
                tab,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn shared_browser_owner_capacity_and_foreign_plan_guards_prevent_effects() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 2, "keep");
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let denied = broker.command("create", "slack", None);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("TAB_LIMIT"));
    assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 2);
    let foreign = broker.adapter("microsoft", &a, json!({"kind": "snapshot"}));
    assert_eq!(foreign["kind"], "error");
    assert_eq!(foreign["data"]["code"], "OWNER_MISMATCH");
    let snapshot = broker.adapter("google", &a, json!({"kind": "snapshot"}));
    assert_eq!(snapshot["kind"], "snapshot");
    let plan = json!({"contract":"jevish.browser/v1", "snapshot_id":snapshot["data"]["snapshot_id"], "document":snapshot["data"]["document"], "operation":"press", "target":null, "value":"Enter", "confidence":1.0, "margin":1.0});
    let rejected = broker.adapter("microsoft", &b, json!({"kind":"execute", "plan":plan}));
    assert_eq!(rejected["kind"], "error");
    assert_eq!(rejected["data"]["code"], "STALE_DOCUMENT");
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 0);
    assert!(
        !broker
            .command("close", "microsoft", Some(&a))
            .status
            .success()
    );
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
    assert!(broker.command("close", "google", Some(&a)).status.success());
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        broker.adapter("google", &a, json!({"kind":"snapshot"}))["data"]["code"],
        "UNKNOWN_TAB"
    );
    assert!(broker.command("create", "slack", None).status.success());
}

#[test]
fn shared_browser_independent_tabs_overlap_without_a_global_operation_lock() {
    let chrome = FakeChrome::new();
    let broker = Arc::new(Broker::start(&chrome, 2, "keep"));
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let (entered, arrivals) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *chrome.state.snapshot_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
        entered,
        release: Mutex::new(released),
    }));
    let first = broker.clone();
    let first = thread::spawn(move || first.adapter("google", &a, json!({"kind":"snapshot"})));
    let second = broker.clone();
    let second = thread::spawn(move || second.adapter("microsoft", &b, json!({"kind":"snapshot"})));
    let first_arrived = arrivals.recv_timeout(TEST_IO_TIMEOUT);
    let second_arrived = arrivals.recv_timeout(TEST_IO_TIMEOUT);
    release.send(()).unwrap();
    release.send(()).unwrap();
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    assert!(
        first_arrived.is_ok() && second_arrived.is_ok(),
        "both tabs must reach the barrier before either receives a response"
    );
    assert_eq!(first["kind"], "snapshot");
    assert_eq!(second["kind"], "snapshot");
    assert_ne!(
        first["data"]["document"]["context_id"],
        second["data"]["document"]["context_id"]
    );
}

#[test]
fn shared_browser_uncertain_creation_keeps_capacity_and_is_not_replayed() {
    let chrome = FakeChrome::new();
    chrome.state.reject_create.store(true, Ordering::SeqCst);
    let broker = Broker::start(&chrome, 1, "keep");
    assert!(!broker.command("create", "google", None).status.success());
    assert!(!broker.command("create", "google", None).status.success());
    assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 1);
    let list = broker.command("list", "google", None);
    assert!(list.status.success());
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list[0]["status"], "uncertain");
}

#[test]
fn shared_browser_server_refuses_a_non_private_socket_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = dir.path().join("browser.sock");
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args([
            "browser",
            "serve",
            "--endpoint",
            "ws://127.0.0.1:1",
            "--socket",
        ])
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("PRIVATE_SOCKET_DIRECTORY"));
    assert!(!socket.exists());
}

fn stop(broker: &mut Broker) {
    let output = cli(&[
        "browser",
        "stop",
        "--socket",
        broker.socket.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(broker.child.wait().unwrap().success());
}

#[test]
fn shared_browser_stop_settles_active_requests_before_explicit_close_policy() {
    let chrome = FakeChrome::new();
    let broker = Arc::new(Broker::start(&chrome, 2, "close"));
    let tab = broker.create("google");
    let (entered, arrival) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *chrome.state.snapshot_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
        entered,
        release: Mutex::new(released),
    }));
    let worker = broker.clone();
    let task = thread::spawn(move || worker.adapter("google", &tab, json!({"kind":"snapshot"})));
    arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
    let stopping = cli(&[
        "browser",
        "stop",
        "--socket",
        broker.socket.to_str().unwrap(),
    ]);
    assert!(stopping.status.success());
    assert_eq!(
        chrome.state.closes.load(Ordering::SeqCst),
        0,
        "an active request still owns the tab"
    );
    release.send(()).unwrap();
    assert_eq!(task.join().unwrap()["kind"], "snapshot");
    let mut broker = Arc::try_unwrap(broker).ok().unwrap();
    assert!(broker.child.wait().unwrap().success());
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
    assert!(!broker.socket.exists());
}

#[test]
fn shared_browser_keep_policy_and_new_run_handles_do_not_retarget_old_requests() {
    let chrome = FakeChrome::new();
    let mut first = Broker::start(&chrome, 1, "keep");
    let old = first.create("google");
    stop(&mut first);
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
    assert!(!first.socket.exists());
    let mut next = Broker::start(&chrome, 1, "keep");
    let current = next.create("google");
    assert_ne!(old, current);
    let rejected = next.adapter("google", &old, json!({"kind":"snapshot"}));
    assert_eq!(rejected["data"]["code"], "UNKNOWN_TAB");
    assert_eq!(
        next.adapter("google", &current, json!({"kind":"snapshot"}))["kind"],
        "snapshot"
    );
    stop(&mut next);
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
}

#[test]
fn shared_browser_rejects_malformed_requests_and_bad_contract_before_effects() {
    use std::os::unix::net::UnixStream;
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    assert_eq!(
        std::fs::metadata(&broker.socket)
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    let mut stream = UnixStream::connect(&broker.socket).unwrap();
    stream.set_read_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
    stream
        .write_all(b"{\"command\":\"stop\",\"unexpected\":true}\n")
        .unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["kind"], "error", "{response}");
    assert_eq!(response["data"]["code"], "INVALID_REQUEST");
    let tab = broker.create("google");
    let invalid = json!({"kind":"execute","plan":{"contract":"other/v9","snapshot_id":"old","document":{"url":"about:blank","title":"Fixture","context_id":"target-0","revision":"revision-1"},"operation":"press","target":null,"value":"Enter","confidence":1.0,"margin":1.0}});
    assert_eq!(
        broker.adapter("google", &tab, invalid)["data"]["code"],
        "INVALID_PLAN"
    );
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 0);
    assert_eq!(
        broker.adapter("google", &tab, json!({"kind":"snapshot"}))["kind"],
        "snapshot"
    );
}

#[test]
fn shared_browser_existing_socket_path_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("browser.sock");
    std::fs::write(&socket, "unrelated existing file").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args([
            "browser",
            "serve",
            "--endpoint",
            "ws://127.0.0.1:1",
            "--socket",
        ])
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        std::fs::read_to_string(socket).unwrap(),
        "unrelated existing file"
    );
}

#[test]
fn shared_browser_invalid_metadata_does_not_echo_file_contents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = dir.path().join("DevToolsActivePort");
    let socket = dir.path().join("browser.sock");
    std::fs::write(&file, "not-a-port\nprivate-test-marker\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args(["browser", "serve", "--endpoint-file"])
        .arg(file)
        .arg("--socket")
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("INVALID_CHROME_METADATA"));
    assert!(!diagnostic.contains("private-test-marker"));
    assert!(!socket.exists());
}

#[test]
fn shared_browser_indeterminate_navigation_requires_a_snapshot_only_on_its_handle() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 2, "keep");
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let first = broker.adapter("google", &a, json!({"kind":"snapshot"}));
    let plan = json!({"contract":"jevish.browser/v1","snapshot_id":first["data"]["snapshot_id"],"document":first["data"]["document"],"operation":"open","target":null,"value":"https://example.test/","confidence":1.0,"margin":1.0});
    chrome
        .state
        .close_after_navigation
        .store(true, Ordering::SeqCst);
    let outcome = broker.adapter("google", &a, json!({"kind":"execute","plan":plan.clone()}));
    assert_eq!(outcome["kind"], "executed");
    assert_eq!(outcome["data"]["status"], "navigation_indeterminate");
    let listed = broker.command("list", "google", None);
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        listed[0]["status"], "needs_snapshot",
        "an unconfirmed navigation must not leave a ready handle"
    );
    let rejected = broker.adapter("google", &a, json!({"kind":"execute","plan":plan}));
    assert_eq!(rejected["data"]["code"], "NEEDS_SNAPSHOT");
    assert_eq!(
        chrome.state.effects.load(Ordering::SeqCst),
        1,
        "uncertain navigation cannot dispatch again"
    );
    let other = broker.adapter("microsoft", &b, json!({"kind":"snapshot"}));
    assert_eq!(
        other["kind"], "snapshot",
        "an independent tab must remain usable"
    );
}

#[test]
fn shared_browser_stop_fences_creation_waiting_in_the_handshake() {
    for policy in ["keep", "close"] {
        let chrome = FakeChrome::new();
        let broker = Arc::new(Broker::start(&chrome, 2, policy));
        let (entered, arrival) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *chrome.state.handshake_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
            entered,
            release: Mutex::new(released),
        }));
        let worker = broker.clone();
        let create = thread::spawn(move || worker.command("create", "google", None));
        arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
        let output = cli(&[
            "browser",
            "stop",
            "--socket",
            broker.socket.to_str().unwrap(),
        ]);
        assert!(output.status.success());
        release.send(()).unwrap();
        let created = create.join().unwrap();
        let mut broker = Arc::try_unwrap(broker).ok().unwrap();
        let status = broker.child.wait().unwrap();
        assert_eq!(
            chrome.state.creates.load(Ordering::SeqCst),
            0,
            "a not-yet-launched reservation cannot create after stop"
        );
        assert!(!created.status.success());
        assert!(String::from_utf8_lossy(&created.stderr).contains("SERVER_STOPPING"));
        assert!(status.success(), "no browser target existed to clean up");
    }
}

#[test]
fn shared_browser_stop_does_not_wait_for_an_already_dispatched_create_reply() {
    for policy in ["keep", "close"] {
        let chrome = FakeChrome::new();
        let broker = Arc::new(Broker::start(&chrome, 2, policy));
        let (entered, arrival) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *chrome.state.create_reply_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
            entered,
            release: Mutex::new(released),
        }));
        let worker = broker.clone();
        let create = thread::spawn(move || worker.command("create", "google", None));
        arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
        assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 1);
        let (acknowledged, acknowledgment) = mpsc::channel();
        let worker = broker.clone();
        let stopping = thread::spawn(move || {
            let output = cli(&[
                "browser",
                "stop",
                "--socket",
                worker.socket.to_str().unwrap(),
            ]);
            acknowledged.send(output.status.success()).unwrap();
        });
        let before_reply = acknowledgment.recv_timeout(TEST_IO_TIMEOUT);
        release.send(()).unwrap();
        let output = create.join().unwrap();
        stopping.join().unwrap();
        let mut broker = Arc::try_unwrap(broker).ok().unwrap();
        let status = broker.child.wait().unwrap();
        assert_eq!(
            before_reply.ok(),
            Some(true),
            "admission must not be held across the create response wait"
        );
        assert!(
            output.status.success(),
            "already-launched creation may settle"
        );
        assert!(status.success());
        assert_eq!(
            chrome.state.closes.load(Ordering::SeqCst),
            usize::from(policy == "close")
        );
    }
}

#[test]
fn shared_browser_tabs_enable_local_focus_without_foreground_activation() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 2, "close");
    let _first = broker.create("first");
    let _second = broker.create("second");
    assert_eq!(
        chrome.state.focus_emulations.load(Ordering::SeqCst),
        2,
        "each owned tab must be ready for trusted pointer input"
    );
    assert_eq!(
        chrome.state.foreground_activations.load(Ordering::SeqCst),
        0,
        "tab-local focus must not activate a tab or foreground the browser"
    );
}

#[test]
fn shared_browser_click_uses_pointer_input_and_rejects_an_intercepted_target() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    let plan = click_plan(&broker, &tab);
    let clicked = broker.adapter(
        "worker",
        &tab,
        json!({"kind":"execute","plan":plan.clone()}),
    );
    assert_eq!(clicked["kind"], "executed");
    assert_eq!(
        chrome.state.mouse_releases.load(Ordering::SeqCst),
        1,
        "click must send browser pointer input"
    );
    assert_eq!(
        chrome.state.script_clicks.load(Ordering::SeqCst),
        0,
        "DOM .click() does not deliver trusted pointer events"
    );
    chrome.state.click_intercepted.store(true, Ordering::SeqCst);
    let blocked = broker.adapter("worker", &tab, json!({"kind":"execute","plan":plan}));
    assert_eq!(blocked["data"]["code"], "STALE_TARGET");
    assert_eq!(
        chrome.state.mouse_releases.load(Ordering::SeqCst),
        1,
        "an overlay must not receive the click"
    );
}

/// A click on the fixture's one actionable node, planned from a fresh snapshot.
fn click_plan(broker: &Broker, tab: &str) -> Value {
    let raw = broker.adapter("worker", tab, json!({"kind":"snapshot"}));
    assert_eq!(raw["kind"], "snapshot", "{raw}");
    json!({"contract":"jevish.browser/v1","snapshot_id":raw["data"]["snapshot_id"],"document":raw["data"]["document"],"operation":"click","target":{"element_id":"e1","fingerprint":"","backend_node_id":42},"value":null,"confidence":1.0,"margin":1.0})
}

#[test]
fn shared_browser_click_with_a_lost_press_reply_is_never_pressed_again() {
    let chrome = FakeChrome::new();
    let lose = &chrome.state.lose_mouse_press_reply;
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    let plan = click_plan(&broker, &tab);
    lose.store(true, Ordering::SeqCst);
    let outcome = broker.adapter(
        "worker",
        &tab,
        json!({"kind":"execute","plan":plan.clone()}),
    );
    assert_eq!(outcome["data"]["code"], "ACTION_UNCONFIRMED", "{outcome}");
    lose.store(false, Ordering::SeqCst);
    let again = broker.adapter("worker", &tab, json!({"kind":"execute","plan":plan}));
    assert_eq!(again["kind"], "error", "{again}");
    assert_eq!(
        chrome.state.mouse_presses.load(Ordering::SeqCst),
        1,
        "a press whose outcome is unknown must not be sent again"
    );
    assert_eq!(
        chrome.state.mouse_releases.load(Ordering::SeqCst),
        0,
        "no release may follow a press that was never confirmed"
    );
    assert_eq!(chrome.state.script_clicks.load(Ordering::SeqCst), 0);
}

#[test]
fn shared_browser_click_with_a_lost_release_reply_is_never_clicked_again() {
    let chrome = FakeChrome::new();
    chrome
        .state
        .withhold_mouse_release_reply
        .store(true, Ordering::SeqCst);
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    let plan = click_plan(&broker, &tab);
    let outcome = broker.adapter(
        "worker",
        &tab,
        json!({"kind":"execute","plan":plan.clone()}),
    );
    assert_eq!(
        outcome["data"]["status"], "navigation_indeterminate",
        "{outcome}"
    );
    let observed = broker.adapter("worker", &tab, json!({"kind":"snapshot"}));
    assert_eq!(observed["kind"], "snapshot", "{observed}");
    let replayed = broker.adapter("worker", &tab, json!({"kind":"execute","plan":plan}));
    assert_eq!(replayed["data"]["code"], "ACTION_UNCONFIRMED", "{replayed}");
    assert_eq!(chrome.state.mouse_presses.load(Ordering::SeqCst), 1);
    assert_eq!(
        chrome.state.mouse_releases.load(Ordering::SeqCst),
        1,
        "a click whose outcome is unknown must not be sent again"
    );
    assert_eq!(chrome.state.script_clicks.load(Ordering::SeqCst), 0);
}

#[test]
fn shared_browser_failed_observation_does_not_prevent_explicit_owned_close() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    chrome.state.reject_snapshot.store(true, Ordering::SeqCst);
    let failed = broker.adapter("worker", &tab, json!({"kind":"snapshot"}));
    assert_eq!(failed["data"]["code"], "OBSERVATION_FAILED");
    let closed = broker.command("close", "worker", Some(&tab));
    assert!(
        closed.status.success(),
        "{}",
        String::from_utf8_lossy(&closed.stderr)
    );
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
}

#[test]
fn shared_browser_navigation_during_snapshot_rejects_mixed_document() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    chrome
        .state
        .navigate_during_snapshot
        .store(true, Ordering::SeqCst);
    let mixed = broker.adapter("worker", &tab, json!({"kind":"snapshot"}));
    assert_eq!(
        mixed["data"]["code"], "STALE_DOCUMENT",
        "mixed accessibility and document identity must not be returned as a valid snapshot"
    );
    let fresh = broker.adapter("worker", &tab, json!({"kind":"snapshot"}));
    assert_eq!(fresh["kind"], "snapshot");
    assert_eq!(fresh["data"]["document"]["revision"], "revision-2");
}

#[test]
fn shared_browser_direct_commands_observe_and_open_without_adapter_plumbing() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("worker");
    let observed = broker.command("snapshot", "worker", Some(&tab));
    assert!(
        observed.status.success(),
        "{}",
        String::from_utf8_lossy(&observed.stderr)
    );
    let raw: Value = serde_json::from_slice(&observed.stdout).unwrap();
    assert_eq!(raw["document"]["url"], "about:blank");
    let foreign = broker.command("snapshot", "other", Some(&tab));
    assert!(!foreign.status.success());
    assert!(String::from_utf8_lossy(&foreign.stderr).contains("OWNER_MISMATCH"));
    for (url, allowed) in [
        ("javascript:alert(1)", false),
        ("https://example.test/", true),
    ] {
        let opened = cli(&[
            "browser",
            "open",
            "--socket",
            broker.socket.to_str().unwrap(),
            "--owner",
            "worker",
            "--tab-id",
            &tab,
            "--url",
            url,
        ]);
        assert_eq!(
            opened.status.success(),
            allowed,
            "{}",
            String::from_utf8_lossy(&opened.stderr)
        );
    }
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 1);
}

#[test]
fn shared_browser_unknown_navigation_allows_observation_but_not_action_replay() {
    let chrome = FakeChrome::new();
    chrome
        .state
        .withhold_navigation_reply
        .store(true, Ordering::SeqCst);
    let broker = Broker::start(&chrome, 1, "keep");
    let tab = broker.create("google");
    let snapshot = broker.adapter("google", &tab, json!({"kind":"snapshot"}));
    let plan = json!({"contract":"jevish.browser/v1","snapshot_id":snapshot["data"]["snapshot_id"],"document":snapshot["data"]["document"],"operation":"open","target":null,"value":"https://example.test/","confidence":1.0,"margin":1.0});
    let outcome = broker.adapter(
        "google",
        &tab,
        json!({"kind":"execute","plan":plan.clone()}),
    );
    assert_eq!(outcome["data"]["status"], "navigation_indeterminate");
    let blocked = broker.adapter(
        "google",
        &tab,
        json!({"kind":"execute","plan":plan.clone()}),
    );
    assert_eq!(blocked["data"]["code"], "NEEDS_SNAPSHOT");
    let observed = broker.adapter("google", &tab, json!({"kind":"snapshot"}));
    assert_eq!(
        observed["kind"], "snapshot",
        "uncertainty must not kill a readable tab"
    );
    let replayed = broker.adapter("google", &tab, json!({"kind":"execute","plan":plan}));
    assert_eq!(replayed["data"]["code"], "ACTION_UNCONFIRMED");
    assert_eq!(
        chrome.state.effects.load(Ordering::SeqCst),
        1,
        "the uncertain navigation must not replay"
    );
    let next = json!({"contract":"jevish.browser/v1","snapshot_id":observed["data"]["snapshot_id"],"document":observed["data"]["document"],"operation":"press","target":null,"value":"Tab","confidence":1.0,"margin":1.0});
    let continued = broker.adapter("google", &tab, json!({"kind":"execute","plan":next}));
    assert_eq!(
        continued["kind"], "executed",
        "a new action can follow fresh observation"
    );
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 3);
}

/// A stand-in browser executable: records how it was launched, then behaves as
/// `behavior` says. The fake CDP server in this test process plays its endpoint.
struct FakeBrowserApp {
    executable: PathBuf,
    profile: PathBuf,
    home: Option<PathBuf>,
    _dir: tempfile::TempDir,
}

const KEYCHAIN_BYPASS_FLAG: &str = if cfg!(target_os = "macos") {
    "--use-mock-keychain"
} else {
    "--password-store=basic"
};

const FAKE_BROWSER_SERVES: &str = r#"echo $$ > "$d/fixture-pid"
printf '%s\n/devtools/browser/fixture\n' "$port" > "$d/DevToolsActivePort"
exec sleep 120"#;

/// Like a real browser, keeps running for a moment after it is asked to close.
const FAKE_BROWSER_EXITS_LATE: &str = r#"echo $$ > "$d/fixture-pid"
printf '%s\n/devtools/browser/fixture\n' "$port" > "$d/DevToolsActivePort"
trap 'sleep 0.5; kill $idle; exit 0' TERM
sleep 120 &
idle=$!
wait"#;

impl FakeBrowserApp {
    fn new(chrome: &FakeChrome, behavior: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let executable = dir.path().join("fake-browser");
        let script = format!(
            "#!/bin/sh\nport={}\nfor a in \"$@\"; do case \"$a\" in --user-data-dir=*) d=\"${{a#--user-data-dir=}}\";; esac; done\nprintf '%s\\n' \"$@\" > \"$d/fixture-args\"\necho launched >> \"$d/fixture-launches\"\n{behavior}\n",
            chrome.address.port()
        );
        std::fs::write(&executable, script).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        *chrome.state.browser_pid_file.lock().unwrap() = Some(profile.join("fixture-pid"));
        Self {
            executable,
            profile,
            home: None,
            _dir: dir,
        }
    }

    /// Create the profile as an earlier run left it: private, marked as
    /// Jevish's, and recording `endpoint_port` as its browser's endpoint.
    fn seed_earlier_run(&self, endpoint_port: u16) {
        std::fs::create_dir(&self.profile).unwrap();
        std::fs::set_permissions(&self.profile, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            self.profile.join("jevish-keychain"),
            serde_json::to_vec(
                &json!({"keychain":"bypass","executable":self.executable.canonicalize().unwrap()}),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            self.profile.join("DevToolsActivePort"),
            format!("{endpoint_port}\n/devtools/browser/fixture\n"),
        )
        .unwrap();
    }

    fn serve(&self, browser_on_exit: &str, on_exit: &str) -> Result<Broker, String> {
        self.serve_with_keychain("bypass", browser_on_exit, on_exit)
    }

    fn serve_with_keychain(
        &self,
        os_keychain: &str,
        browser_on_exit: &str,
        on_exit: &str,
    ) -> Result<Broker, String> {
        Broker::launch_at_home(
            self.home.as_deref(),
            &[
                "--browser-executable",
                self.executable.to_str().unwrap(),
                "--profile-dir",
                self.profile.to_str().unwrap(),
                "--browser-on-exit",
                browser_on_exit,
                "--os-keychain",
                os_keychain,
            ],
            2,
            on_exit,
        )
    }

    fn launches(&self) -> usize {
        std::fs::read_to_string(self.profile.join("fixture-launches"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    fn running(&self) -> bool {
        let Ok(pid) = std::fs::read_to_string(self.profile.join("fixture-pid")) else {
            return false;
        };
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

impl Drop for FakeBrowserApp {
    fn drop(&mut self) {
        if !self.running() {
            return;
        }
        if let Ok(pid) = std::fs::read_to_string(self.profile.join("fixture-pid")) {
            let _ = Command::new("kill")
                .arg(pid.trim())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[test]
fn managed_browser_launches_a_private_dedicated_profile_and_quits_it_on_stop() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_EXITS_LATE);
    let mut broker = app.serve("quit", "close").unwrap();
    let profile = app.profile.canonicalize().unwrap();
    assert_eq!(
        std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
        0o700,
        "a created profile must be private"
    );
    assert_eq!(
        std::fs::read_to_string(profile.join("fixture-args")).unwrap(),
        format!(
            "--user-data-dir={}\n--remote-debugging-port=0\n--no-first-run\n--no-default-browser-check\n{KEYCHAIN_BYPASS_FLAG}\nabout:blank\n",
            profile.display()
        ),
        "the launch must stay on Chrome's loopback default with no security-disabling flag"
    );
    let tab = broker.create("worker");
    assert_eq!(
        broker.adapter("worker", &tab, json!({"kind":"snapshot"}))["kind"],
        "snapshot"
    );
    stop(&mut broker);
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
    assert_eq!(chrome.state.browser_quits.load(Ordering::SeqCst), 1);
    assert!(!app.running(), "quit must wait for the browser process");
    assert_eq!(app.launches(), 1);
}

#[test]
fn managed_browser_kept_on_exit_is_reattached_without_a_second_launch() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_EXITS_LATE);
    let mut first = app.serve("keep", "keep").unwrap();
    first.create("worker");
    stop(&mut first);
    assert!(app.running(), "keep must leave the browser running");
    assert_eq!(chrome.state.browser_quits.load(Ordering::SeqCst), 0);

    let mut second = app.serve("quit", "keep").unwrap();
    assert_eq!(app.launches(), 1, "a live profile browser must be reused");
    second.create("worker");
    stop(&mut second);
    assert_eq!(chrome.state.browser_quits.load(Ordering::SeqCst), 1);
    assert!(
        !app.running(),
        "an attached browser must also be confirmed gone"
    );
}

#[test]
fn managed_browser_profile_keeps_the_keychain_choice_it_was_created_with() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    let mut first = app.serve_with_keychain("use", "quit", "keep").unwrap();
    let args = std::fs::read_to_string(app.profile.join("fixture-args")).unwrap();
    assert!(
        !args.contains(KEYCHAIN_BYPASS_FLAG),
        "the operating system keychain was requested: {args}"
    );
    stop(&mut first);

    let diagnostic = app
        .serve_with_keychain("bypass", "quit", "keep")
        .err()
        .unwrap();
    assert!(
        diagnostic.contains("PROFILE_KEYCHAIN_MISMATCH"),
        "{diagnostic}"
    );
    assert_eq!(
        app.launches(),
        1,
        "a browser that would discard the stored sessions must not start"
    );
}

#[test]
fn managed_browser_profile_refuses_a_different_browser_executable() {
    let chrome = FakeChrome::new();
    let mut app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    let mut first = app.serve_with_keychain("use", "quit", "keep").unwrap();
    stop(&mut first);
    let other = app.executable.with_file_name("different-browser");
    std::fs::copy(&app.executable, &other).unwrap();
    app.executable = other;
    let diagnostic = match app.serve_with_keychain("use", "quit", "keep") {
        Ok(mut unexpected) => {
            stop(&mut unexpected);
            panic!("a different browser executable must not open an existing profile");
        }
        Err(diagnostic) => diagnostic,
    };
    assert!(
        diagnostic.contains("PROFILE_BROWSER_MISMATCH"),
        "{diagnostic}"
    );
    assert_eq!(
        app.launches(),
        1,
        "the replacement must not touch stored sessions"
    );
}

#[test]
fn managed_browser_relaunches_when_the_recorded_endpoint_is_dead() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    let dead = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    app.seed_earlier_run(dead.port());
    let mut broker = app.serve("quit", "keep").unwrap();
    assert_eq!(app.launches(), 1);
    broker.create("worker");
    stop(&mut broker);
}

#[test]
fn managed_browser_never_adopts_or_quits_a_browser_on_another_profile() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    // Another profile's live browser answers on the endpoint this profile
    // recorded, as after a reused port or a copied metadata file.
    let foreign = FakeChrome::new();
    let mut foreign_process = Command::new("sleep").arg("120").spawn().unwrap();
    let foreign_dir = tempfile::tempdir().unwrap();
    let foreign_pid = foreign_dir.path().join("fixture-pid");
    std::fs::write(&foreign_pid, foreign_process.id().to_string()).unwrap();
    *foreign.state.browser_pid_file.lock().unwrap() = Some(foreign_pid);
    *foreign.state.foreign_command_line.lock().unwrap() =
        Some("/fixture/browser --user-data-dir=/another/profile --remote-debugging-port=0".into());
    app.seed_earlier_run(foreign.address.port());

    let mut broker = app.serve("quit", "close").unwrap();
    assert_eq!(app.launches(), 1, "the foreign browser must not be adopted");
    broker.create("worker");
    stop(&mut broker);
    assert_eq!(foreign.state.creates.load(Ordering::SeqCst), 0);
    assert_eq!(foreign.state.browser_quits.load(Ordering::SeqCst), 0);
    assert!(
        foreign_process.try_wait().unwrap().is_none(),
        "the foreign browser process must keep running"
    );
    assert_eq!(chrome.state.browser_quits.load(Ordering::SeqCst), 1);
    foreign_process.kill().unwrap();
    foreign_process.wait().unwrap();
}

#[test]
fn managed_browser_profile_serves_one_broker_at_a_time() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    let mut first = app.serve("quit", "keep").unwrap();
    let diagnostic = app.serve("quit", "keep").err().unwrap();
    assert!(diagnostic.contains("PROFILE_BUSY"), "{diagnostic}");
    assert_eq!(app.launches(), 1);
    assert_eq!(chrome.state.browser_quits.load(Ordering::SeqCst), 0);
    first.create("worker");
    stop(&mut first);
}

#[test]
fn managed_browser_start_failures_are_reported_without_a_broker() {
    let chrome = FakeChrome::new();
    let exits = FakeBrowserApp::new(&chrome, "exit 21");
    let diagnostic = exits.serve("quit", "keep").err().unwrap();
    assert!(diagnostic.contains("BROWSER_START_FAILED"), "{diagnostic}");
    assert_eq!(exits.launches(), 1, "a failed launch must not be repeated");

    let mut missing = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    missing.executable = missing.profile.with_file_name("absent-browser");
    let diagnostic = missing.serve("quit", "keep").err().unwrap();
    assert!(
        diagnostic.contains("BROWSER_EXECUTABLE_UNAVAILABLE"),
        "{diagnostic}"
    );
    assert!(!missing.profile.exists(), "nothing may be created for it");
}

#[test]
fn managed_browser_refuses_shared_or_personal_profile_directories() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    std::fs::create_dir(&app.profile).unwrap();
    std::fs::set_permissions(&app.profile, std::fs::Permissions::from_mode(0o755)).unwrap();
    let diagnostic = app.serve("quit", "keep").err().unwrap();
    assert!(
        diagnostic.contains("PRIVATE_PROFILE_DIRECTORY"),
        "{diagnostic}"
    );

    let home = tempfile::tempdir().unwrap();
    let personal = home.path().join(if cfg!(target_os = "macos") {
        "Library/Application Support/Google/Chrome"
    } else {
        ".config/google-chrome"
    });
    let mut personal_app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    personal_app.home = Some(home.path().to_owned());
    personal_app.profile = personal.join("fixture-profile");
    let diagnostic = personal_app.serve("quit", "keep").err().unwrap();
    assert!(diagnostic.contains("PROFILE_NOT_DEDICATED"), "{diagnostic}");
    assert!(!personal_app.profile.exists());

    // Any other browser's profile is private and owned by the same user, so
    // only its contents tell it apart from a directory Jevish created.
    let elsewhere = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    std::fs::create_dir(&elsewhere.profile).unwrap();
    std::fs::set_permissions(&elsewhere.profile, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(elsewhere.profile.join("Local State"), "{}").unwrap();
    let diagnostic = elsewhere.serve("quit", "keep").err().unwrap();
    assert!(diagnostic.contains("PROFILE_NOT_DEDICATED"), "{diagnostic}");
    assert!(!elsewhere.profile.join("jevish-keychain").exists());
    assert_eq!(
        app.launches() + personal_app.launches() + elsewhere.launches(),
        0
    );

    // A path that only resolves into a personal location writes nothing there.
    let link = home.path().join("link");
    std::fs::create_dir_all(&personal).unwrap();
    std::os::unix::fs::symlink(&personal, &link).unwrap();
    let mut linked = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    linked.home = Some(home.path().to_owned());
    linked.profile = link.join("fixture-profile");
    let diagnostic = linked.serve("quit", "keep").err().unwrap();
    assert!(diagnostic.contains("PROFILE_NOT_DEDICATED"), "{diagnostic}");
    assert!(!personal.join("fixture-profile").exists());
}

#[test]
fn managed_browser_profile_survives_a_run_that_died_while_recording_its_keychain_choice() {
    let chrome = FakeChrome::new();
    let app = FakeBrowserApp::new(&chrome, FAKE_BROWSER_SERVES);
    std::fs::create_dir(&app.profile).unwrap();
    std::fs::set_permissions(&app.profile, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(app.profile.join("jevish-broker.lock"), "").unwrap();
    std::fs::write(app.profile.join("jevish-keychain.new"), "").unwrap();
    let mut broker = app.serve("quit", "keep").unwrap();
    stop(&mut broker);
    assert_eq!(app.launches(), 1);
}

#[test]
fn managed_browser_requires_an_explicit_browser_exit_policy_and_one_source() {
    let no_policy = cli(&[
        "browser",
        "serve",
        "--browser-executable",
        "/unused/browser",
        "--profile-dir",
        "/unused/profile",
        "--socket",
        "/unused/browser.sock",
        "--max-tabs",
        "1",
        "--on-exit",
        "keep",
    ]);
    assert!(!no_policy.status.success());
    let diagnostic = String::from_utf8(no_policy.stderr).unwrap();
    assert!(diagnostic.contains("--browser-on-exit"), "{diagnostic}");
    assert!(diagnostic.contains("--os-keychain"), "{diagnostic}");

    let two_sources = cli(&[
        "browser",
        "serve",
        "--endpoint",
        "ws://127.0.0.1:1/devtools/browser/fixture",
        "--browser-executable",
        "/unused/browser",
        "--profile-dir",
        "/unused/profile",
        "--browser-on-exit",
        "keep",
        "--os-keychain",
        "bypass",
        "--socket",
        "/unused/browser.sock",
        "--max-tabs",
        "1",
        "--on-exit",
        "keep",
    ]);
    assert!(!two_sources.status.success());
    let diagnostic = String::from_utf8(two_sources.stderr).unwrap();
    assert!(diagnostic.contains("cannot be used with"), "{diagnostic}");
}
