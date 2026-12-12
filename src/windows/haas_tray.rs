//! (Haas fork) The tray's Haas update item: a background check against
//! the fork's GitHub releases, and the install hand-off.
//!
//! The running Hex cannot swap its own files (the upgrade's swap stops
//! on locked files, and the GUI holds them), so installing from the
//! tray spawns `hex haas-upgrade` as a detached helper and quits; the
//! helper waits for this process to exit, installs, and starts Hex
//! again. Its outcome waits in a result file the restarted Hex reports
//! once at startup.

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::desktop::i18n::tr;
use crate::desktop::tray_menu::HaasUpdateItem;
use crate::windows::haas_upgrade::{self, TrayCheck};

#[derive(Clone, Debug)]
enum State {
    Idle,
    Checking,
    Current { version: String },
    Available { version: String, build: String },
    /// The install hand-off has started; Hex is on its way out.
    Installing,
    Failed,
}

static STATE: Mutex<State> = Mutex::new(State::Idle);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static AUTO_CHECKED: AtomicBool = AtomicBool::new(false);

fn set(state: State) {
    *STATE.lock().unwrap() = state;
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Bumped on every state change; the tray rebuild loop watches it, so a
/// finished background check redraws the menu without a publish.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// The tray item for the current state, or None when this install has
/// no Haas build marker (pre-marker packages keep the CLI bootstrap).
/// `hold_install` disables the install form (a meeting is recording:
/// installing quits Hex), mirroring how Restart to update is held.
pub(crate) fn item(hold_install: bool) -> Option<HaasUpdateItem> {
    if !haas_upgrade::marker_present() {
        return None;
    }
    let (label, enabled, install) = match &*STATE.lock().unwrap() {
        State::Idle => (tr("Check for Haas updates").to_owned(), true, false),
        State::Checking => (tr("Checking for Haas updates…").to_owned(), false, false),
        State::Current { version } => {
            (format!("{} ({version})", tr("Haas is up to date")), true, false)
        }
        State::Available { version, .. } => (
            format!("{} ({version})", tr("Install Haas update")),
            !hold_install,
            true,
        ),
        State::Installing => (tr("Installing Haas update…").to_owned(), false, false),
        State::Failed => (tr("Haas update check failed — retry").to_owned(), true, false),
    };
    Some(HaasUpdateItem {
        label,
        enabled,
        install,
    })
}

/// The once-at-startup automatic check.
pub(crate) fn start_auto_check() {
    if AUTO_CHECKED.swap(true, Ordering::Relaxed) {
        return;
    }
    if haas_upgrade::marker_present() {
        request_check();
    }
}

fn request_check() {
    {
        let mut state = STATE.lock().unwrap();
        if matches!(*state, State::Checking) {
            return;
        }
        *state = State::Checking;
    }
    GENERATION.fetch_add(1, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("haas-update-check".into())
        .spawn(|| {
            let next = match haas_upgrade::tray_check() {
                TrayCheck::NotMarked => State::Idle,
                TrayCheck::Current { version } => State::Current { version },
                TrayCheck::Available { version, build } => State::Available { version, build },
                TrayCheck::Failed(message) => {
                    tracing::warn!(%message, "the Haas update check failed");
                    State::Failed
                }
            };
            set(next);
        });
    if spawned.is_err() {
        set(State::Failed);
    }
}

/// The tray item's check form was picked: (re)run the check.
pub(crate) fn on_check() {
    request_check();
}

/// The tray item's install form was picked. Starts the install
/// hand-off and returns true: the caller quits Hex, and the helper
/// takes it from there. Any other state is a stale menu event and
/// does nothing.
pub(crate) fn on_install() -> bool {
    let available = match &*STATE.lock().unwrap() {
        State::Available { build, .. } => Some(build.clone()),
        _ => None,
    };
    match available {
        Some(build) => begin_install(&build),
        None => false,
    }
}

fn begin_install(expect_build: &str) -> bool {
    // Claim the hand-off first, so a second pick (or a queued event)
    // cannot start another helper.
    set(State::Installing);
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let Ok(exe) = std::env::current_exe() else {
        set(State::Failed);
        return false;
    };
    // The helper gets no console handles: this process's console, if
    // any, goes away with it, and the helper reports through the
    // result file instead.
    let spawned = Command::new(&exe)
        .args([
            "haas-upgrade",
            "--yes",
            "--wait-pid",
            &std::process::id().to_string(),
            "--relaunch",
            "--expect-build",
            expect_build,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn();
    match spawned {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, "could not start the haas-upgrade helper");
            set(State::Failed);
            false
        }
    }
}

/// Reports the outcome a tray install left behind, once, at startup.
pub(crate) fn show_pending_result() {
    let Some(result) = haas_upgrade::take_result() else {
        return;
    };
    let (text, error) = match result.status.as_str() {
        "updated" => (
            format!(
                "Hex was updated to {} (build {}).",
                result.version, result.build
            ),
            false,
        ),
        "failed" => (format!("The Haas update failed: {}", result.message), true),
        _ => (result.message.clone(), false),
    };
    haas_upgrade::message_box(&text, error);
}
