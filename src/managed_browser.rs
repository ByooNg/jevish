//! A browser process that Jevish runs on its own persistent profile.
//!
//! The profile directory is the identity: one broker holds its lock, and the
//! browser that answers on the profile's recorded loopback endpoint is the one
//! to use. A broker attaches to that browser when it is alive and starts one
//! otherwise, so cookies and storage outlive both broker and browser restarts.
//! No other browser profile is read, copied, or contacted.

use crate::backend::cdp::CdpBackend;
use crate::browser::chrome_endpoint;
use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const QUIT_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const LOCK_FILE: &str = "jevish-broker.lock";
const ENDPOINT_FILE: &str = "DevToolsActivePort";
const KEYCHAIN_FILE: &str = "jevish-keychain";
/// Follows the profile argument on every launch; `live_browser` matches the pair.
const DEBUGGING_PORT_ARGUMENT: &str = "--remote-debugging-port=0";

/// Default user-data directories of everyday browsers, relative to the home
/// directory. A managed profile inside one would automate a personal profile.
#[cfg(target_os = "macos")]
const PERSONAL_PROFILE_ROOTS: [&str; 2] = [
    "Library/Application Support/Google",
    "Library/Application Support/Chromium",
];
#[cfg(not(target_os = "macos"))]
const PERSONAL_PROFILE_ROOTS: [&str; 4] = [
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/google-chrome-unstable",
    ".config/chromium",
];

/// What happens to the managed browser process when its broker exits.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BrowserExit {
    /// Leave the browser running; the next broker on this profile attaches to it.
    Keep,
    /// Ask the browser to close and wait for its process to exit.
    Quit,
}

/// Where the browser gets the key that encrypts cookies and saved passwords
/// in the profile.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsKeychain {
    /// From the operating system's keychain. The browser's first network
    /// request waits for keychain access, which can need a person at the screen.
    Use,
    /// From a fixed key built into every copy of the browser. Never prompts;
    /// the profile directory's permissions are then the only protection for
    /// its cookies. Only for throwaway profiles holding generated test data.
    Bypass,
}

impl OsKeychain {
    fn name(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::Bypass => "bypass",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileIdentity {
    keychain: OsKeychain,
    executable: PathBuf,
}

pub struct Launch {
    pub executable: PathBuf,
    pub profile: PathBuf,
    pub headless: bool,
    pub os_keychain: OsKeychain,
    pub on_exit: BrowserExit,
}

pub struct ManagedBrowser {
    endpoint: String,
    process_id: u32,
    child: Option<Child>,
    on_exit: BrowserExit,
    _profile_lock: File,
}

impl ManagedBrowser {
    /// Attach to the live browser on this profile, or start one. A start is
    /// attempted once; a browser that exits or stays silent is an error.
    pub fn acquire(launch: Launch) -> Result<Self> {
        // A bare name would be checked here as a file but searched on PATH by spawn.
        let executable = launch
            .executable
            .canonicalize()
            .context("BROWSER_EXECUTABLE_UNAVAILABLE: --browser-executable cannot be resolved")?;
        let file = fs::metadata(&executable).ok();
        if !file.is_some_and(|file| file.is_file() && file.mode() & 0o111 != 0) {
            bail!("BROWSER_EXECUTABLE_UNAVAILABLE: --browser-executable is not an executable file")
        }
        let profile = private_profile(&launch.profile)?;
        let profile_lock = lock_profile(&profile)?;
        bind_profile(&profile, launch.os_keychain, &executable)?;
        let (endpoint, process_id, child) = match live_browser(&profile) {
            Some((endpoint, process_id)) => (endpoint, process_id, None),
            None => start(&executable, &launch, &profile)?,
        };
        Ok(Self {
            endpoint,
            process_id,
            child,
            on_exit: launch.on_exit,
            _profile_lock: profile_lock,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// True when this broker started the browser rather than attaching to it.
    pub fn launched(&self) -> bool {
        self.child.is_some()
    }

    /// Apply the exit policy. Quit sends one close request and reports a
    /// browser that outlives it; the process is never killed, because a kill
    /// can lose cookies and storage that a normal exit writes to the profile.
    pub fn release(mut self) -> Result<()> {
        if self.on_exit == BrowserExit::Keep || self.exited() {
            return Ok(());
        }
        let deadline = Instant::now() + QUIT_TIMEOUT;
        let requested = CdpBackend::quit_browser(&self.endpoint);
        while !self.exited() {
            if Instant::now() >= deadline {
                let request = match requested {
                    Ok(()) => "was sent".to_owned(),
                    Err(error) => format!("failed ({error:#})"),
                };
                bail!(
                    "BROWSER_QUIT_UNCONFIRMED: the close request {request} and the browser process is still running; it was not killed"
                )
            }
            thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }

    fn exited(&mut self) -> bool {
        if let Some(child) = &mut self.child {
            // Reap our own child, or its finished process stays signalable.
            let _ = child.try_wait();
        }
        // SAFETY: signal 0 delivers nothing; it only reports whether the process exists.
        let missing = unsafe { libc::kill(self.process_id as libc::pid_t, 0) } == -1;
        missing && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

/// Resolve the profile directory, creating it private when it is absent.
///
/// An existing directory is accepted only when it is empty or carries the
/// record Jevish wrote on its first run. A list of known browser locations
/// cannot name every browser's default profile, and a personal profile is
/// already private and owned by its user, so it would pass every other check.
fn private_profile(requested: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(requested).context("invalid --profile-dir")?;
    outside_personal_profiles(&absolute)?;
    // A symlinked parent can lead into a personal location; resolve what
    // already exists before creating anything beneath it.
    if let Some(existing) = absolute
        .ancestors()
        .find_map(|path| path.canonicalize().ok())
    {
        outside_personal_profiles(&existing)?;
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&absolute)
        .context("PRIVATE_PROFILE_DIRECTORY: the profile directory cannot be created")?;
    let profile = absolute
        .canonicalize()
        .context("PRIVATE_PROFILE_DIRECTORY: the profile directory is unavailable")?;
    outside_personal_profiles(&profile)?;
    if profile.to_str().is_none() {
        // The path is compared with the browser's reported command line as text.
        bail!("PRIVATE_PROFILE_DIRECTORY: the profile path must be valid UTF-8")
    }
    let metadata = fs::metadata(&profile)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        bail!("PRIVATE_PROFILE_DIRECTORY: use a directory owned by you with mode 0700")
    }
    let unmarked = !profile.join(KEYCHAIN_FILE).is_file();
    if unmarked && fs::read_dir(&profile)?.any(|entry| !is_broker_lock(entry)) {
        bail!(
            "PROFILE_NOT_DEDICATED: --profile-dir holds files Jevish did not create; choose a new or empty directory"
        )
    }
    Ok(profile)
}

/// The lock file and the staged record can precede the record when an earlier
/// run stopped between them.
fn is_broker_lock(entry: std::io::Result<fs::DirEntry>) -> bool {
    entry.is_ok_and(|entry| {
        let name = entry.file_name();
        name == LOCK_FILE || name.to_str() == Some(&staged_keychain_name())
    })
}

fn staged_keychain_name() -> String {
    format!("{KEYCHAIN_FILE}.new")
}

fn outside_personal_profiles(profile: &Path) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).context(
        "PROFILE_NOT_DEDICATED: HOME is not set, so default browser profile locations cannot be ruled out",
    )?;
    let homes = [home.canonicalize().ok(), Some(home)];
    for home in homes.iter().flatten() {
        if PERSONAL_PROFILE_ROOTS
            .iter()
            .any(|root| profile.starts_with(home.join(root)))
        {
            bail!(
                "PROFILE_NOT_DEDICATED: --profile-dir is inside a default browser profile location; choose a directory used only by Jevish"
            )
        }
    }
    Ok(())
}

/// One broker per profile: a second one could quit or relaunch the browser
/// under the first. The kernel drops the lock when this process ends.
fn lock_profile(profile: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(profile.join(LOCK_FILE))
        .context("PROFILE_BUSY: the profile lock is unavailable")?;
    // SAFETY: the descriptor is open for the lifetime of `file`.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("PROFILE_BUSY: another Jevish broker is serving this profile")
    }
    Ok(file)
}

/// A browser product and its keychain mode determine the cookie encryption
/// key. Bind both before starting it: another product can discard cookies even
/// when both products use the OS keychain. Resolve executable aliases first so
/// a symlink to the same browser does not count as changing products.
fn bind_profile(profile: &Path, requested: OsKeychain, executable: &Path) -> Result<()> {
    let record = profile.join(KEYCHAIN_FILE);
    match fs::read(&record) {
        Ok(bytes) => {
            let recorded: ProfileIdentity = serde_json::from_slice(&bytes)
                .context("INVALID_PROFILE_IDENTITY: use a new profile directory")?;
            if recorded.keychain != requested {
                bail!(
                    "PROFILE_KEYCHAIN_MISMATCH: this profile was created with --os-keychain {}; changing it would discard its stored sessions",
                    recorded.keychain.name()
                )
            }
            if recorded.executable != executable {
                bail!(
                    "PROFILE_BROWSER_MISMATCH: use this profile's original browser executable, or a new profile directory"
                )
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Publish by rename so an interrupted write cannot leave a partial record.
            let staged = profile.join(staged_keychain_name());
            let mut file = File::create(&staged)?;
            let identity = ProfileIdentity {
                keychain: requested,
                executable: executable.into(),
            };
            serde_json::to_writer(&mut file, &identity)?;
            file.flush()?;
            file.sync_all()?;
            fs::rename(&staged, &record).context("the profile identity cannot be written")
        }
        Err(error) => Err(error).context("the profile identity cannot be read"),
    }
}

/// The browser of this profile answering on the endpoint the profile last
/// recorded, if any.
///
/// The record outlives its browser, and a browser accepts a connection on its
/// port whatever browser the record was written for. So a recorded endpoint can
/// reach another profile's browser, for instance after the port is reused.
/// Only a browser that reports this profile as its data directory counts;
/// adopting any other would automate it and later apply the exit policy to it.
fn live_browser(profile: &Path) -> Option<(String, u32)> {
    let endpoint = chrome_endpoint(&profile.join(ENDPOINT_FILE)).ok()?;
    let (process_id, command_line) = CdpBackend::browser_process(&endpoint).ok()?;
    let own = format!("{} {DEBUGGING_PORT_ARGUMENT}", profile_argument(profile));
    command_line
        .contains(&own)
        .then_some((endpoint, process_id))
}

fn profile_argument(profile: &Path) -> String {
    format!("--user-data-dir={}", profile.display())
}

fn start(
    executable: &Path,
    launch: &Launch,
    profile: &Path,
) -> Result<(String, u32, Option<Child>)> {
    let mut command = Command::new(executable);
    // Port 0 lets the browser pick a free port on its loopback-only default
    // address. Nothing here relaxes the sandbox or any web security check.
    command
        .arg(profile_argument(profile))
        .arg(DEBUGGING_PORT_ARGUMENT)
        .arg("--no-first-run")
        .arg("--no-default-browser-check");
    if launch.os_keychain == OsKeychain::Bypass {
        command.arg(if cfg!(target_os = "macos") {
            "--use-mock-keychain"
        } else {
            "--password-store=basic"
        });
    }
    if launch.headless {
        command.arg("--headless=new");
    }
    let mut child = command
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group: a terminal interrupt aimed at the broker
        // must not take down a browser whose exit policy is to keep running.
        .process_group(0)
        .spawn()
        .context("BROWSER_START_FAILED: the browser executable could not be started")?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some((endpoint, process_id)) = live_browser(profile) {
            return Ok((endpoint, process_id, Some(child)));
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "BROWSER_START_FAILED: the browser exited ({status}) before exposing its endpoint; another browser process may be using this profile"
            )
        }
        if Instant::now() >= deadline {
            // Never adopted, so it is ours to stop: left alone it would hold the profile.
            let _ = child.kill();
            let _ = child.wait();
            bail!("BROWSER_START_TIMEOUT: the browser did not expose its endpoint; it was stopped")
        }
        thread::sleep(POLL_INTERVAL);
    }
}
