#!/usr/bin/env python3
"""Live check of `jevish browser serve --profile-dir` against a real browser.

Usage: tests/managed_browser_live.py JEVISH_BINARY BROWSER_EXECUTABLE use|bypass [--headed]

The third argument is the --os-keychain choice the profile is created with.
With `use`, the browser needs keychain access before it loads a page; when
the system asks and nobody answers, the navigation rows fail.

Runs the public CLI only. It starts a browser on a new temporary profile,
serves generated pages from a loopback HTTP server, and removes the profile
when it ends. It never reads or signals a browser it did not start. Each row
prints PASS or FAIL; the exit status is nonzero when any row fails.
"""

import http.server
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

TOKEN = "fixture-%d" % os.getpid()
FORM = """<!doctype html><title>Fixture form</title><h1>Fixture form</h1>
<label>Full name <input id="name"></label>
<label>Email <input id="email"></label>
<label>Notes <input id="notes" value="untouched control"></label>
<button id="save">Save</button> <button id="discard">Discard</button>
<p id="result" role="status"></p>
<script>
document.getElementById('save').onclick = () => {
  document.cookie = 'jevish_fixture=%s; max-age=86400; path=/';
  localStorage.setItem('jevish_fixture', '%s');
  const v = id => document.getElementById(id).value;
  document.getElementById('result').textContent =
    'saved name=' + v('name') + ' email=' + v('email') + ' notes=' + v('notes');
};
document.getElementById('discard').onclick = () => {
  document.getElementById('result').textContent = 'discarded';
};
</script>""" % (TOKEN, TOKEN)
# A control built like many real ones: it acts on pointer events, and only on
# input the browser itself produced. A scripted .click() reaches neither.
POINTER = """<!doctype html><title>Pointer fixture</title><h1>Pointer fixture</h1>
<button id="confirm">Confirm order</button>
<div style="position:relative;display:inline-block">
  <button id="covered">Archive record</button>
  <div id="veil" style="position:absolute;inset:0"></div>
</div>
<p id="result" role="status">nothing yet</p>
<script>
const seen = [];
const note = event => { if (event.isTrusted) seen.push(event.type); };
const confirm = document.getElementById('confirm');
for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) confirm.addEventListener(type, note);
confirm.addEventListener('click', event => {
  note(event);
  document.getElementById('result').textContent = 'confirm saw ' + seen.join(',');
});
document.getElementById('covered').addEventListener('click', () => {
  document.getElementById('result').textContent = 'covered button activated';
});
document.getElementById('veil').addEventListener('click', () => {
  document.getElementById('result').textContent = 'veil activated';
});
</script>"""
SHADOW = """<!doctype html><title>Shadow fixture</title><h1>Shadow fixture</h1>
<div id="host"></div><p id="result" role="status">nothing yet</p>
<script>
const outer = document.getElementById('host').attachShadow({mode:'open'});
outer.innerHTML = '<div id="inner"></div>';
const inner = outer.getElementById('inner').attachShadow({mode:'SHADOW_MODE'});
inner.innerHTML = `<button id="confirm">Confirm shadow action</button>
<div style="position:relative;display:inline-block">
<button id="covered">Archive shadow action</button>
<div id="veil" style="position:absolute;inset:0"></div></div>`;
for (const [id, text] of [['confirm','shadow confirmed'],['covered','covered activated'],['veil','veil activated']]) {
  inner.getElementById(id).addEventListener('click', event => {
    if (event.isTrusted) document.getElementById('result').textContent = text;
  });
}
</script>"""
STATE = """<!doctype html><title>Stored state</title><h1>Stored state</h1>
<p id="state"></p>
<script>document.getElementById('state').textContent =
  'cookie=[' + document.cookie + '] storage=[' + localStorage.getItem('jevish_fixture') + ']';
</script>"""

state_cookies = []


class Pages(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = {"/form": FORM, "/state": STATE, "/pointer": POINTER,
                "/shadow": SHADOW.replace("SHADOW_MODE", "open"),
                "/closed-shadow": SHADOW.replace("SHADOW_MODE", "closed")}.get(self.path)
        if self.path == "/state":
            state_cookies.append(self.headers.get("Cookie", ""))
        self.send_response(200 if body else 404)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write((body or "").encode())

    def log_message(self, *_):
        pass


class Check:
    def __init__(self):
        self.failed = 0

    def row(self, name, ok, detail=""):
        self.failed += 0 if ok else 1
        print("%s  %s%s" % ("PASS" if ok else "FAIL", name, "  [%s]" % detail if detail else ""), flush=True)


class Live:
    def __init__(self, jevish, browser, keychain, headed):
        self.jevish, self.browser, self.keychain, self.headed = jevish, browser, keychain, headed
        self.root = tempfile.mkdtemp(prefix="jevish-live.")
        os.chmod(self.root, 0o700)
        self.profile = os.path.join(self.root, "profile")
        self.runs = 0
        self.server = None

    def cli(self, *args, stdin=None):
        return subprocess.run([self.jevish, *args], input=stdin, capture_output=True, text=True, timeout=240)

    def serve(self, browser_on_exit, executable=None, profile=None, os_keychain=None):
        """Start a broker; return (process, socket, ready line or None, stderr)."""
        self.runs += 1
        run = os.path.join(self.root, "run%d" % self.runs)
        os.mkdir(run, 0o700)
        socket = os.path.join(run, "browser.sock")
        args = [self.jevish, "browser", "serve", "--browser-executable", executable or self.browser,
                "--profile-dir", profile or self.profile, "--browser-on-exit", browser_on_exit,
                "--os-keychain", os_keychain or self.keychain,
                "--socket", socket, "--max-tabs", "3", "--on-exit", "close"]
        if not self.headed:
            args.append("--headless")
        process = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        line = process.stdout.readline()
        if not line:
            return process, socket, None, process.communicate(timeout=60)[1]
        return process, socket, json.loads(line), ""

    def stop(self, process, socket):
        self.cli("browser", "stop", "--socket", socket)
        return process.wait(timeout=90), process.stderr.read()

    def tab(self, socket, owner):
        return json.loads(self.cli("browser", "create", "--socket", socket, "--owner", owner).stdout)["tab_id"]

    def open(self, socket, owner, tab, path):
        url = "http://127.0.0.1:%d%s" % (self.server.server_address[1], path)
        return self.cli("browser", "open", "--socket", socket, "--owner", owner, "--tab-id", tab, "--url", url)

    def text(self, socket, owner, tab):
        """Names and values of every accessibility node in a fresh snapshot."""
        out = self.cli("browser", "snapshot", "--socket", socket, "--owner", owner, "--tab-id", tab)
        if out.returncode != 0:
            return "ERROR " + out.stderr.strip()
        return " | ".join("%s %s" % (n["name"], n["value"]) for n in json.loads(out.stdout)["nodes"])

    def act(self, socket, owner, tab, instruction, operation):
        """Snapshot through execute with the offline decision engine, on one owned tab."""
        return self.cli("run", instruction, "--operation", operation, "--backend", "process",
                        "--adapter", self.jevish, "--", "browser", "adapter", "--socket", socket,
                        "--owner", owner, "--tab-id", tab)

    def browser_pids(self):
        out = subprocess.run(["pgrep", "-f", "--", "--user-data-dir=" + os.path.realpath(self.profile)],
                             capture_output=True, text=True).stdout.split()
        return [int(pid) for pid in out]

    def main_pid(self):
        """The browser process: the one whose parent is not another profile process."""
        pids = self.browser_pids()
        for pid in pids:
            parent = subprocess.run(["ps", "-o", "ppid=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
            if parent and int(parent) not in pids:
                return pid
        return None

    def gone(self, pid, seconds=30):
        deadline = time.time() + seconds
        while time.time() < deadline:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            time.sleep(0.1)
        return False


def other_browsers():
    """Browser main processes on this machine. None of this test's are running when it is called."""
    out = subprocess.run(["ps", "-axo", "pid=,comm="], capture_output=True, text=True).stdout
    names = ("Google Chrome", "Google Chrome for Testing", "Chromium", "chrome", "chromium")
    return sorted(int(line.split(None, 1)[0]) for line in out.splitlines()
                  if os.path.basename(line.split(None, 1)[1].strip()) in names)


def main():
    if len(sys.argv) < 4 or sys.argv[3] not in ("use", "bypass"):
        sys.exit(__doc__)
    live = Live(os.path.abspath(sys.argv[1]), sys.argv[2], sys.argv[3], "--headed" in sys.argv[4:])
    check = Check()
    live.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Pages)
    threading.Thread(target=live.server.serve_forever, daemon=True).start()
    before = other_browsers()
    brokers = []
    try:
        version = subprocess.run([live.browser, "--version"], capture_output=True, text=True).stdout.strip()
        print("jevish %s | browser %s | os-keychain %s | profile %s" % (live.cli("--version").stdout.strip(), version, live.keychain, live.profile), flush=True)

        # 1. First start: launch, private profile, loopback-only endpoint.
        a, sock_a, ready, err = live.serve("quit")
        brokers.append(a)
        check.row("first serve launches the browser", ready == {"kind": "ready", "browser": "launched"}, str(ready or err))
        check.row("profile directory is private", os.stat(live.profile).st_mode & 0o777 == 0o700)
        pid_a = live.main_pid()
        listen = subprocess.run(["lsof", "-nP", "-a", "-p", str(pid_a), "-iTCP", "-sTCP:LISTEN"],
                                capture_output=True, text=True).stdout.splitlines()[1:]
        check.row("debugging endpoint listens on loopback only",
                  bool(listen) and all("TCP 127.0.0.1:" in line for line in listen), "; ".join(l.split()[-2] for l in listen))
        command = subprocess.run(["ps", "-o", "command=", "-p", str(pid_a)], capture_output=True, text=True).stdout
        bypassed = "--use-mock-keychain" in command or "--password-store=basic" in command
        check.row("the browser was started with --os-keychain %s" % live.keychain, bypassed == (live.keychain == "bypass"))
        check.row("no sandbox or web-security flag on the browser",
                  not any(flag in command for flag in ("--no-sandbox", "--disable-web-security", "--remote-debugging-address", "--remote-allow-origins")))

        # 2. Two owned tabs: navigate, fill distinct values, click, read back.
        alpha, beta = live.tab(sock_a, "alpha"), live.tab(sock_a, "beta")
        opened = [live.open(sock_a, owner, tab, "/form") for owner, tab in (("alpha", alpha), ("beta", beta))]
        check.row("open navigates both owned tabs",
                  all(o.returncode == 0 and json.loads(o.stdout)["status"] == "navigation_completed" for o in opened),
                  " / ".join((o.stdout or o.stderr).strip().replace("\n", " ")[:120] for o in opened))
        values = {"alpha": ("Ada Alpha", "ada@alpha.test", alpha), "beta": ("Bo Beta", "bo@beta.test", beta)}
        results = {}

        def work(owner):
            name, email, tab = values[owner]
            steps = [live.act(sock_a, owner, tab, 'fill the Full name field with "%s"' % name, "fill"),
                     live.act(sock_a, owner, tab, 'fill the Email field with "%s"' % email, "fill"),
                     live.act(sock_a, owner, tab, 'click the Save button', "click")]
            results[owner] = steps

        threads = [threading.Thread(target=work, args=(owner,)) for owner in values]
        [t.start() for t in threads]
        [t.join() for t in threads]
        for owner, (name, email, tab) in values.items():
            steps = results[owner]
            check.row("%s: fill, fill, click all execute" % owner, all(s.returncode == 0 for s in steps),
                      " / ".join(s.stderr.strip()[:160] for s in steps if s.returncode))
            page = live.text(sock_a, owner, tab)
            other = values["beta" if owner == "alpha" else "alpha"]
            check.row("%s: page reads back its own values and the untouched control" % owner,
                      "saved name=%s email=%s notes=untouched control" % (name, email) in page and other[0] not in page,
                      page[-160:])
        live.open(sock_a, "alpha", alpha, "/pointer")
        covered = live.act(sock_a, "alpha", alpha, "click the Archive record button", "click")
        after = live.text(sock_a, "alpha", alpha)
        check.row("a click on a covered button is refused and reaches nothing",
                  covered.returncode != 0 and "nothing yet" in after,
                  (covered.stderr.strip().splitlines() or [""])[-1][:120] + " / " + after[-60:])
        trusted = live.act(sock_a, "alpha", alpha, "click the Confirm order button", "click")
        after = live.text(sock_a, "alpha", alpha)
        check.row("click delivers trusted pointer down, up and click",
                  trusted.returncode == 0
                  and "confirm saw pointerdown,mousedown,pointerup,mouseup,click" in after, after[-90:])

        for path in ("/shadow", "/closed-shadow"):
            live.open(sock_a, "alpha", alpha, path)
            covered = live.act(sock_a, "alpha", alpha, "click the Archive shadow action button", "click")
            after = live.text(sock_a, "alpha", alpha)
            check.row(path + ": covered shadow button is refused without activation",
                      covered.returncode != 0 and "nothing yet" in after, after[-100:])
            clicked = live.act(sock_a, "alpha", alpha, "click the Confirm shadow action button", "click")
            after = live.text(sock_a, "alpha", alpha)
            check.row(path + ": exposed shadow button receives a trusted click",
                      clicked.returncode == 0 and "shadow confirmed" in after,
                      clicked.stderr.strip()[-120:] + " / " + after[-100:])

        foreign = live.cli("browser", "snapshot", "--socket", sock_a, "--owner", "beta", "--tab-id", alpha)
        check.row("another owner cannot read a tab", "OWNER_MISMATCH" in foreign.stderr, foreign.stderr.strip())

        # 3. Quit policy: broker stops, browser process exits.
        status, err = live.stop(a, sock_a)
        check.row("stop with quit exits cleanly", status == 0, err.strip())
        check.row("browser process exited after quit", live.gone(pid_a) and not live.browser_pids())

        # 4. Persistence across a browser and broker restart.
        b, sock_b, ready, err = live.serve("keep")
        brokers.append(b)
        check.row("second serve launches a new browser", ready == {"kind": "ready", "browser": "launched"}, str(ready or err))
        pid_b = live.main_pid()
        stale = live.cli("browser", "snapshot", "--socket", sock_b, "--owner", "alpha", "--tab-id", alpha)
        check.row("a tab handle from the earlier run is rejected", "UNKNOWN_TAB" in stale.stderr, stale.stderr.strip())
        gamma = live.tab(sock_b, "gamma")
        live.open(sock_b, "gamma", gamma, "/state")
        page = live.text(sock_b, "gamma", gamma)
        check.row("cookie and localStorage survive the restart (page readback)",
                  "cookie=[jevish_fixture=%s] storage=[%s]" % (TOKEN, TOKEN) in page, page[-120:])
        check.row("cookie survives the restart (server saw it)",
                  bool(state_cookies) and state_cookies[-1] == "jevish_fixture=" + TOKEN, str(state_cookies[-1:]))

        # 5. Keep policy, then reattach without a relaunch.
        status, err = live.stop(b, sock_b)
        check.row("stop with keep leaves the browser running", status == 0 and live.main_pid() == pid_b, err.strip())
        c, sock_c, ready, err = live.serve("quit")
        brokers.append(c)
        check.row("third serve attaches to the same browser",
                  ready == {"kind": "ready", "browser": "attached"} and live.main_pid() == pid_b, str(ready or err))
        delta = live.tab(sock_c, "delta")
        live.open(sock_c, "delta", delta, "/state")
        check.row("attached browser still has the stored state", "storage=[%s]" % TOKEN in live.text(sock_c, "delta", delta))

        # 6. Conflicts and failures.
        d, _, ready, err = live.serve("quit")
        brokers.append(d)
        check.row("a second broker on the profile is refused", ready is None and "PROFILE_BUSY" in err, err.strip())
        check.row("the refused broker left the browser alone", live.main_pid() == pid_b)
        e, _, ready, err = live.serve("quit", executable=os.path.join(live.root, "absent-browser"),
                                      profile=os.path.join(live.root, "unused-profile"))
        brokers.append(e)
        check.row("a missing executable is reported", ready is None and "BROWSER_EXECUTABLE_UNAVAILABLE" in err, err.strip())

        # 7. The browser exits under a running broker.
        os.kill(pid_b, signal.SIGTERM)
        check.row("fixture: browser terminated under the broker", live.gone(pid_b))
        read = live.cli("browser", "snapshot", "--socket", sock_c, "--owner", "delta", "--tab-id", delta)
        check.row("reading a tab of the exited browser fails clearly",
                  read.returncode != 0 and ("OBSERVATION_FAILED" in read.stderr or "TAB_UNCERTAIN" in read.stderr), read.stderr.strip())
        created = live.cli("browser", "create", "--socket", sock_c, "--owner", "delta")
        check.row("creating a tab in the exited browser fails clearly",
                  created.returncode != 0 and "CREATE_NOT_STARTED" in created.stderr, created.stderr.strip())
        check.row("the broker did not relaunch the browser", not live.browser_pids())
        status, err = live.stop(c, sock_c)
        check.row("stop reports the tab it could not close; quit is already satisfied",
                  status != 0 and "CLOSE_UNCONFIRMED" in err and "BROWSER_QUIT_UNCONFIRMED" not in err, err.strip())

        # 8. Recovery after that exit: a new serve relaunches and state is intact.
        f, sock_f, ready, err = live.serve("quit")
        brokers.append(f)
        check.row("serve after the exit launches again", ready == {"kind": "ready", "browser": "launched"}, str(ready or err))
        omega = live.tab(sock_f, "omega")
        live.open(sock_f, "omega", omega, "/state")
        check.row("state survives the unplanned exit", "storage=[%s]" % TOKEN in live.text(sock_f, "omega", omega))
        status, err = live.stop(f, sock_f)
        check.row("final stop quits the browser", status == 0 and not live.browser_pids(), err.strip())

        g, _, ready, err = live.serve("quit", os_keychain="bypass" if live.keychain == "use" else "use")
        brokers.append(g)
        check.row("the profile's keychain choice cannot change", ready is None and "PROFILE_KEYCHAIN_MISMATCH" in err and not live.browser_pids(), err.strip())

        check.row("no other browser process started or stopped", other_browsers() == before,
                  "%s -> %s" % (before, other_browsers()))
    finally:
        for process in brokers:
            if process.poll() is None:
                process.kill()
        for pid in live.browser_pids():
            os.kill(pid, signal.SIGTERM)
        live.server.shutdown()
        shutil.rmtree(live.root, ignore_errors=True)
    print("%s: %d failed" % ("FAILED" if check.failed else "ALL PASS", check.failed))
    sys.exit(1 if check.failed else 0)


if __name__ == "__main__":
    main()
