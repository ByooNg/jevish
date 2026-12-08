# A dedicated persistent browser

`jevish browser serve --profile-dir` runs the owned-tab broker on a browser that Jevish starts itself, on a profile directory used only for this purpose. Your everyday Chrome is not contacted, so Chrome's "Allow remote debugging?" prompt never appears. Cookies and site storage stay in the profile directory and survive broker and browser restarts.

Sign-ins do not move over from another profile. Sign in once in the dedicated browser's own window; later runs reuse that session for as long as the site keeps it valid.

## Start

Use a browser signed by its vendor, such as the Google Chrome you already have installed. A second instance started on its own `--profile-dir` shares nothing with your everyday Chrome but the program file: it has its own window, cookies and sign-ins. Jevish does not download a browser.

```sh
RUNTIME_DIR=$(mktemp -d)
chmod 700 "$RUNTIME_DIR"
jevish browser serve \
  --browser-executable "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
  --profile-dir "$HOME/.local/state/jevish/browser-profile" \
  --browser-on-exit keep \
  --os-keychain use \
  --socket "$RUNTIME_DIR/browser.sock" \
  --max-tabs 3 \
  --on-exit close
```

The server prints one line when it is ready:

| Line | Meaning |
| --- | --- |
| `{"kind":"ready","browser":"launched"}` | No browser was running on the profile, so this server started one |
| `{"kind":"ready","browser":"attached"}` | A browser was already running on the profile and this server connected to it |

Every other `browser` command (`create`, `open`, `snapshot`, `adapter`, `list`, `close`, `stop`) works as described in [Parallel owned tabs](shared-chrome.md).

## Flow

```mermaid
flowchart TD
  classDef step fill:#0f172a,stroke:#67e8f9,stroke-width:2px,color:#ffffff;
  S["jevish browser serve --profile-dir"] --> L["Take the profile lock"]
  L -->|held by another broker| X["PROFILE_BUSY"]
  L --> P{"Does a browser answer on the profile's recorded endpoint?"}
  P -->|yes| A["Attach"]
  P -->|no| N["Start the browser once on the profile"]
  N -->|exits or stays silent| F["BROWSER_START_FAILED or BROWSER_START_TIMEOUT"]
  N --> R["Ready: owned tabs over the private socket"]
  A --> R
  R --> T["browser stop"]
  T -->|--browser-on-exit keep| K["Browser keeps running for the next serve"]
  T -->|--browser-on-exit quit| Q["Browser.close, then wait for the process to exit"]
  class S,L,X,P,A,N,F,R,T,K,Q step;
  linkStyle default stroke:#67e8f9,stroke-width:3px;
```

## Choices you make

| Flag | Effect |
| --- | --- |
| `--browser-executable PATH` | The browser to run. Required; there is no default and no `PATH` search |
| `--profile-dir DIR` | The persistent profile. Created with mode 0700 when absent. An existing directory must be owned by you with no group or other access, and must be empty or one that Jevish created. Directories inside Chrome's or Chromium's default profile locations are refused |
| `--browser-on-exit keep` | The browser keeps running after the server exits. The next server on the profile attaches to it |
| `--browser-on-exit quit` | The server sends one `Browser.close` and waits for the browser process to exit, which lets the browser write its cookies and storage to disk |
| `--os-keychain use` | The browser encrypts stored cookies and saved passwords with a key from the operating system's keychain. Use this for any profile you sign in to. On Linux with no Secret Service or KWallet running, Chromium falls back on its own to the fixed built-in key |
| `--os-keychain bypass` | The browser uses a fixed key built into every copy of the browser and never touches the keychain. Stored cookies are then readable by anything that can read the profile directory. Only for throwaway profiles holding generated test data; never sign in to one |
| `--headless` | Start the browser without a window. Leave it off when you need to sign in by hand |

`--browser-on-exit` has no default, because either answer can surprise: `keep` leaves a process running, and `quit` closes a window you may be using.

`--os-keychain` has no default either, so that weakening the protection of stored sessions is never an accident.

With `use`, the browser's first network request waits for keychain access. macOS grants it silently to a vendor-signed browser whose keychain item it already trusts. It asks instead when the browser is signed ad hoc, as Chrome for Testing builds are: each build counts as a different program. Until someone answers, no page loads: `open` returns `navigation_indeterminate` and the next snapshot fails with `OBSERVATION_FAILED`. Answer the system prompt yourself, or use a vendor-signed browser. Do not switch a signed-in profile to `bypass` to get past it.

On macOS, start the broker in the logged-in user's GUI session, for example with a user LaunchAgent. An SSH session can start signed Chrome and load pages while keychain access fails with `errSecInteractionNotAllowed` (-25308): cookies work in memory but are not written to disk. A successful page load is not proof that sign-ins will survive restart. Resolve keychain access in the GUI session; never switch to `bypass` for real sign-ins.

A profile records its keychain choice and canonical browser executable. Another keychain mode or browser product may use a different encryption key and discard stored cookies. The server refuses those changes before launch with `PROFILE_KEYCHAIN_MISMATCH` or `PROFILE_BROWSER_MISMATCH`. A symlink to the same executable is accepted. To change browsers or keychain mode, use a new profile and sign in again.

`--headless` applies only when this server starts the browser. An attached browser keeps the mode it was started in.

## What the browser is started with

```text
--user-data-dir=<profile>  --remote-debugging-port=0  --no-first-run  --no-default-browser-check  [keychain bypass]  [--headless=new]  about:blank
```

The keychain bypass is `--use-mock-keychain` on macOS and `--password-store=basic` on Linux.

Port 0 makes the browser choose a free port on 127.0.0.1, its default debugging address. Jevish reads the port from the profile's `DevToolsActivePort` file and accepts loopback endpoints only. No flag turns off the sandbox, site isolation, or any web security check.

The debugging port is reachable by any process on the same machine, as with every loopback debugging port. The private socket directory and the 0700 profile protect the broker socket and the files on disk, not that port. Do not run a managed browser on a machine whose other local users you do not trust.

## Failures

| Situation | Result |
| --- | --- |
| The executable is missing or not executable | `BROWSER_EXECUTABLE_UNAVAILABLE`; nothing is created |
| The profile directory is group- or world-accessible, or not yours | `PRIVATE_PROFILE_DIRECTORY`; no browser starts |
| The profile directory is inside a default Chrome or Chromium location, or holds files Jevish did not create | `PROFILE_NOT_DEDICATED`; no browser starts and nothing is written |
| The profile's recorded endpoint is answered by a browser running on a different profile | That browser is ignored: no tab is created in it and it is never asked to close. The server starts its own browser |
| `--os-keychain` differs from the value the profile was created with | `PROFILE_KEYCHAIN_MISMATCH`; no browser starts |
| The browser executable resolves to a different path from the profile's original browser | `PROFILE_BROWSER_MISMATCH`; no browser starts |
| Another Jevish server is serving the profile | `PROFILE_BUSY`; the running server and its browser are untouched |
| The browser exits before it exposes its endpoint, for example because a browser without debugging already uses the profile | `BROWSER_START_FAILED`; the start is not repeated |
| The browser runs but exposes no endpoint within 30 seconds | `BROWSER_START_TIMEOUT`; the server stops the process it started |
| The profile's recorded endpoint is from an earlier browser that is gone | The server starts a new browser |
| The browser exits while the server runs | Tabs fail with the broker's usual codes (`OBSERVATION_FAILED`, `ACTION_UNCONFIRMED`, `TAB_UNCERTAIN`), and `create` returns `CREATE_NOT_STARTED`. The server does not restart the browser and replays nothing. Stop it and serve again |
| `quit` was requested but the browser is still running after 30 seconds | `BROWSER_QUIT_UNCONFIRMED`; the process is not killed |

A server that is killed cannot apply its exit policy. The browser keeps running and the next server attaches to it.

Tab handles belong to one server run. After a restart, create new tabs; a handle from the earlier run returns `UNKNOWN_TAB`. With `--on-exit keep`, tabs from earlier runs stay open in the browser and no later server lists them.

## Check it on your machine

`tests/managed_browser_live.py` drives the public CLI against a real browser on a temporary profile with generated local pages:

```sh
python3 tests/managed_browser_live.py target/debug/jevish "/path/to/browser" use
```

It checks launch, two owned tabs filled and clicked in parallel, a click that needs trusted pointer events, a refused click on a covered button, a cookie and `localStorage` value across a browser restart, attach without relaunch, and that no other browser process started or stopped. Of the failures above it covers a busy profile, a missing executable, a changed keychain choice, and a browser that exits under the server; `cargo test` covers the profile refusals and a browser that exits at start. The two 30-second timeouts have no automated check. It needs a real browser, so CI does not run it.
