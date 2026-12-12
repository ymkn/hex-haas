//! `hex haas-upgrade` (Haas fork only): update this portable install from
//! the fork's GitHub releases.
//!
//! Each Haas package carries a `haas-build.json` marker next to `hex.exe`
//! (variant, channel, version, build). Each published release carries a
//! `manifest.json` with the same fields plus every variant's asset name,
//! size and SHA-256. The command compares the two, downloads its own
//! variant's zip, verifies size and SHA-256, and swaps the files in place.
//! Windows allows renaming a running executable, so `hex.exe` itself is
//! renamed aside (`hex.exe.upgrade-old`) and replaced; the other files are
//! lock-checked first, so a running Hex makes the command stop before it
//! changes anything instead of leaving a half-swapped folder.
//!
//! Channels: `stable` follows the newest `hex-v*` release, `daily`
//! follows the rolling `haas-daily` prerelease. Packages published before
//! the marker existed have no `haas-build.json`; one run with `--variant`
//! installs a current package and writes the marker.
//! Installation requires `--yes`: the command never reads stdin. hex.exe
//! is a GUI-subsystem binary, so a launching shell does not wait for it
//! and an interactive prompt would race the shell for console input.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const REPO: &str = "ymkn/hex-haas";
const MARKER_FILE: &str = "haas-build.json";
const OLD_EXE_FILE: &str = "hex.exe.upgrade-old";
const MANIFEST_LIMIT: u64 = 256 * 1024;
const DOWNLOAD_LIMIT: u64 = 1024 * 1024 * 1024;

/// Variants this binary's architecture can install.
const VARIANTS: &[&str] = if cfg!(target_arch = "aarch64") {
    &["arm64"]
} else {
    &["gpu", "cpu"]
};

#[derive(Clone, Deserialize)]
pub(crate) struct BuildMarker {
    variant: String,
    channel: String,
    version: String,
    build: String,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Manifest {
    channel: String,
    version: String,
    build: String,
    assets: BTreeMap<String, Asset>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Asset {
    file: String,
    sha256: String,
    size: u64,
}

/// The tray's install hand-off: the GUI spawns this command detached and
/// quits; the helper waits for it to exit, installs, records the outcome
/// next to hex.exe, and starts Hex again.
pub(crate) struct TrayRun {
    pub wait_pid: u32,
    pub relaunch: bool,
    pub expect_build: Option<String>,
}

pub fn run(
    check_only: bool,
    yes: bool,
    channel: Option<String>,
    variant: Option<String>,
    tray: Option<TrayRun>,
) -> u8 {
    let result = match tray {
        // --check keeps its report-only meaning even with tray flags.
        Some(tray) if !check_only => execute_tray(tray),
        _ => execute(check_only, yes, channel, variant),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("haas-upgrade: {error:#}");
            1
        }
    }
}

fn execute(
    check_only: bool,
    yes: bool,
    channel_arg: Option<String>,
    variant_arg: Option<String>,
) -> Result<()> {
    let exe = std::env::current_exe().wrap_err("cannot locate the running hex.exe")?;
    let dir = exe
        .parent()
        .ok_or_else(|| eyre!("hex.exe has no parent folder"))?
        .to_path_buf();

    // A previous upgrade's renamed-aside executable is dead weight once its
    // process is gone; remove it best-effort (it stays if still locked).
    let stale = dir.join(OLD_EXE_FILE);
    if stale.is_file() && stale != exe {
        let _ = fs::remove_file(&stale);
    }

    // The installed line prints before the fetch, as it always has:
    // a failed check still leaves the user knowing what is installed.
    if let Ok(installed) = read_marker(&dir, variant_arg.as_deref()) {
        println!(
            "Installed: Hex Haas {} ({} channel, {} build)",
            installed.version, installed.variant, installed.build
        );
    }
    let checked = check(&dir, channel_arg.as_deref(), variant_arg.as_deref())?;
    let local = &checked.local;
    let channel = &checked.channel;
    // The exact re-run command the report-only paths point at, keeping any
    // --channel / --variant overrides this invocation was given.
    let mut rerun = String::from("hex haas-upgrade --yes");
    if channel_arg.is_some() {
        rerun.push_str(&format!(" --channel {channel}"));
    }
    if let Some(variant) = &variant_arg {
        rerun.push_str(&format!(" --variant {variant}"));
    }

    let (manifest, asset) = match &checked.outcome {
        CheckOutcome::ChannelOlder { version } => {
            println!("The {channel} channel is older ({version}); nothing to do.");
            return Ok(());
        }
        CheckOutcome::UpToDate => {
            println!("Already up to date on the {channel} channel.");
            return Ok(());
        }
        CheckOutcome::Available { manifest, asset } => (manifest, asset),
    };
    println!(
        "Update available: {} build {} -> {} build {} ({}, {:.1} MiB)",
        local.version,
        local.build,
        manifest.version,
        manifest.build,
        asset.file,
        asset.size as f64 / 1_048_576.0
    );
    if check_only {
        println!("Run `{rerun}` to install it.");
        return Ok(());
    }
    if !yes {
        // Deliberately no interactive prompt: hex.exe is a GUI-subsystem
        // binary, so the launching shell does not wait for it and its own
        // prompt races this process for console input; a [y/N] read_line
        // here starves. --yes is the confirmation.
        println!("Nothing was installed. Run `{rerun}` to download and install it.");
        return Ok(());
    }

    let scratch = std::env::temp_dir().join(format!("hex-haas-upgrade-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).wrap_err("cannot create the upgrade scratch folder")?;
    let outcome = download_verify_and_swap(channel, &local.version, asset, &dir, &exe, &scratch);
    let _ = fs::remove_dir_all(&scratch);
    outcome?;
    println!(
        "Updated to {} build {}. Restart Hex to run it.",
        manifest.version, manifest.build
    );
    println!("The previous hex.exe is kept as {OLD_EXE_FILE} until a later run removes it.");
    Ok(())
}

/// The local build marker, or a synthesized one for pre-marker packages
/// when the user names the variant once with `--variant`.
fn read_marker(dir: &Path, variant_arg: Option<&str>) -> Result<BuildMarker> {
    let path = dir.join(MARKER_FILE);
    if path.is_file() {
        let text = fs::read_to_string(&path).wrap_err("cannot read haas-build.json")?;
        let marker: BuildMarker =
            serde_json::from_str(&text).wrap_err("haas-build.json is not valid")?;
        return Ok(marker);
    }
    match variant_arg {
        Some(variant) => Ok(BuildMarker {
            variant: variant.to_owned(),
            channel: "stable".to_owned(),
            version: crate::VERSION.to_owned(),
            build: String::new(),
        }),
        None => bail!(
            "no {MARKER_FILE} next to hex.exe: this package predates update markers. \
             Run `hex haas-upgrade --variant {}` once, with the variant of this package ({}), \
             to move onto a marked package.",
            VARIANTS[0],
            VARIANTS.join(" or ")
        ),
    }
}

fn manifest_url(channel: &str) -> String {
    if channel == "daily" {
        format!("https://github.com/{REPO}/releases/download/haas-daily/manifest.json")
    } else {
        format!("https://github.com/{REPO}/releases/latest/download/manifest.json")
    }
}

fn asset_url(channel: &str, file: &str) -> String {
    if channel == "daily" {
        format!("https://github.com/{REPO}/releases/download/haas-daily/{file}")
    } else {
        format!("https://github.com/{REPO}/releases/latest/download/{file}")
    }
}

fn fetch_manifest(channel: &str, version: &str) -> Result<Manifest> {
    let url = manifest_url(channel);
    let agent = crate::net::agent(&url, |config| {
        config
            .https_only(true)
            .max_redirects(10)
            .http_status_as_error(true)
            .timeout_global(Some(Duration::from_secs(60)))
    });
    let mut response = agent
        .get(&url)
        .header("User-Agent", format!("hex-haas/{channel}/{version}"))
        .call()
        .map_err(|error| {
            eyre!(
                "{}. If this is a 404, the newest {channel} release predates manifest.json; \
                 install one current package by hand and upgrades work from then on.",
                crate::net::unreachable(&url, &error)
            )
        })?;
    let mut text = String::new();
    response
        .body_mut()
        .with_config()
        .limit(MANIFEST_LIMIT + 1)
        .reader()
        .take(MANIFEST_LIMIT + 1)
        .read_to_string(&mut text)
        .wrap_err("the release manifest is not UTF-8")?;
    if text.len() as u64 > MANIFEST_LIMIT {
        bail!("the release manifest is too large");
    }
    serde_json::from_str(&text).wrap_err("the release manifest is not valid JSON")
}

/// Numeric components of a version, for ordering: "3.3.1" -> [3, 3, 1].
/// Non-numeric components (a `-dev` tag) drop out, and builds order by
/// their `yyyyMMdd-HHmm` string, so versions compare first, builds second.
fn version_parts(version: &str) -> Vec<u64> {
    version
        .split(['.', '-'])
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

fn download_verify_and_swap(
    channel: &str,
    version: &str,
    asset: &Asset,
    dir: &Path,
    exe: &Path,
    scratch: &Path,
) -> Result<()> {
    let url = asset_url(channel, &asset.file);
    let zip_path = scratch.join(&asset.file);
    println!("Downloading {} ...", asset.file);
    let agent = crate::net::agent(&url, |config| {
        config
            .https_only(true)
            .max_redirects(10)
            .http_status_as_error(true)
            .timeout_global(Some(Duration::from_secs(15 * 60)))
    });
    let mut response = agent
        .get(&url)
        .header("User-Agent", format!("hex-haas/{channel}/{version}"))
        .call()
        .map_err(|error| eyre!("{}", crate::net::unreachable(&url, &error)))?;
    let mut out = File::create(&zip_path).wrap_err("cannot create the downloaded zip")?;
    let mut reader = response.body_mut().with_config().limit(DOWNLOAD_LIMIT).reader();
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = reader.read(&mut buffer).wrap_err("download failed midway")?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        out.write_all(&buffer[..read])
            .wrap_err("cannot write the downloaded zip")?;
        total += read as u64;
    }
    drop(out);
    if total != asset.size {
        bail!(
            "downloaded size {total} does not match the manifest's {}",
            asset.size
        );
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if digest != asset.sha256 {
        bail!("downloaded SHA-256 {digest} does not match the manifest's {}", asset.sha256);
    }
    println!("Verified against the manifest (size and SHA-256).");

    let staging = scratch.join("staging");
    fs::create_dir_all(&staging).wrap_err("cannot create the staging folder")?;
    let status = Command::new("tar")
        .arg("-xf")
        .arg(&zip_path)
        .arg("-C")
        .arg(&staging)
        .status()
        .wrap_err("cannot run tar.exe to unpack the update")?;
    if !status.success() {
        bail!("tar.exe failed to unpack the update (exit {status})");
    }
    let root = content_root(&staging)?;
    swap_in(&root, dir, exe)
}

/// The folder holding the package files: the staging folder itself, or its
/// single child folder when the zip wraps one.
fn content_root(staging: &Path) -> Result<PathBuf> {
    let entries: Vec<PathBuf> = fs::read_dir(staging)
        .wrap_err("cannot read the unpacked update")?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    if entries.len() == 1 && entries[0].is_dir() {
        return Ok(entries[0].clone());
    }
    Ok(staging.to_path_buf())
}

fn swap_in(root: &Path, dir: &Path, exe: &Path) -> Result<()> {
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(root).wrap_err("cannot read the unpacked update")? {
        let path = entry?.path();
        if path.is_file() {
            files.push(path);
        }
    }
    if !files.iter().any(|path| path.file_name() == exe.file_name()) {
        bail!("the update package does not contain hex.exe");
    }
    // Lock preflight: every existing target but the running executable
    // itself must be writable, so a running Hex (its speech worker locks
    // speech.exe/speech.dll) stops the upgrade before anything changes.
    for path in &files {
        let name = path.file_name().unwrap();
        if Some(name) == exe.file_name() {
            continue;
        }
        let target = dir.join(name);
        if target.is_file() {
            OpenOptions::new().write(true).open(&target).map_err(|error| {
                eyre!(
                    "{} is in use ({error}). Quit Hex completely, then run `hex haas-upgrade` again.",
                    target.display()
                )
            })?;
        }
    }
    // Install plain files first, then hex.exe, then the marker last: the
    // marker only ever describes a fully swapped install.
    let exe_name = exe.file_name().unwrap();
    let marker_name = std::ffi::OsStr::new(MARKER_FILE);
    let mut ordered: Vec<&PathBuf> = files
        .iter()
        .filter(|path| {
            let name = path.file_name().unwrap();
            name != exe_name && name != marker_name
        })
        .collect();
    if let Some(path) = files.iter().find(|path| path.file_name().unwrap() == exe_name) {
        ordered.push(path);
    }
    if let Some(path) = files
        .iter()
        .find(|path| path.file_name().unwrap() == marker_name)
    {
        ordered.push(path);
    }
    let backup = dir.join(OLD_EXE_FILE);
    let mut renamed = false;
    for path in ordered {
        let name = path.file_name().unwrap();
        let target = dir.join(name);
        if name == exe_name {
            if backup.is_file() {
                let _ = fs::remove_file(&backup);
            }
            fs::rename(exe, &backup).wrap_err("cannot rename the running hex.exe aside")?;
            renamed = true;
        }
        if let Err(error) = fs::copy(path, &target) {
            if renamed {
                // Roll the executable back so the folder still runs.
                let _ = fs::remove_file(exe);
                let _ = fs::rename(&backup, exe);
            }
            return Err(error).wrap_err_with(|| format!("cannot install {}", target.display()));
        }
    }
    Ok(())
}

/// The outcome of comparing the local marker with the channel's manifest.
pub(crate) struct Check {
    pub local: BuildMarker,
    pub channel: String,
    pub outcome: CheckOutcome,
}

pub(crate) enum CheckOutcome {
    /// The channel's newest build is not newer than the installed one.
    UpToDate,
    /// The channel is behind the installed build (a hand-installed newer
    /// package, or a channel whose newest release was withdrawn).
    ChannelOlder { version: String },
    /// A newer build is published and has an asset for this variant.
    Available { manifest: Manifest, asset: Asset },
}

/// Reads the marker, resolves the channel and variant, fetches the
/// manifest, and compares. Shared by the CLI report and the tray.
pub(crate) fn check(
    dir: &Path,
    channel_arg: Option<&str>,
    variant_arg: Option<&str>,
) -> Result<Check> {
    let mut local = read_marker(dir, variant_arg)?;
    if let Some(variant) = variant_arg {
        local.variant = variant.to_owned();
    }
    if !VARIANTS.contains(&local.variant.as_str()) {
        bail!(
            "variant '{}' cannot run on this architecture (expected one of: {})",
            local.variant,
            VARIANTS.join(", ")
        );
    }
    let channel = channel_arg
        .map(str::to_owned)
        .unwrap_or_else(|| local.channel.clone());
    if channel != "stable" && channel != "daily" {
        bail!("channel must be 'stable' or 'daily', not '{channel}'");
    }
    let manifest = fetch_manifest(&channel, &local.version)?;
    if manifest.channel != channel {
        bail!(
            "the {channel} channel served a '{}' manifest; refusing to use it",
            manifest.channel
        );
    }
    let outcome = match version_parts(&manifest.version).cmp(&version_parts(&local.version)) {
        Ordering::Less => CheckOutcome::ChannelOlder {
            version: manifest.version.clone(),
        },
        Ordering::Equal if manifest.build <= local.build => CheckOutcome::UpToDate,
        _ => {
            let asset = manifest
                .assets
                .get(&local.variant)
                .ok_or_else(|| {
                    eyre!(
                        "the {channel} manifest has no asset for variant '{}'",
                        local.variant
                    )
                })?
                .clone();
            CheckOutcome::Available { manifest, asset }
        }
    };
    Ok(Check {
        local,
        channel,
        outcome,
    })
}

/// The folder hex.exe runs from: this install's folder.
fn install_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().wrap_err("cannot locate the running hex.exe")?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| eyre!("hex.exe has no parent folder"))
}

/// Whether this install carries a Haas build marker. The tray hides its
/// update item without one; pre-marker packages bootstrap via the CLI.
pub(crate) fn marker_present() -> bool {
    install_dir()
        .map(|dir| dir.join(MARKER_FILE).is_file())
        .unwrap_or(false)
}

/// The tray's check, in the tray's own terms.
pub(crate) enum TrayCheck {
    NotMarked,
    Current { version: String },
    Available { version: String, build: String },
    Failed(String),
}

pub(crate) fn tray_check() -> TrayCheck {
    let dir = match install_dir() {
        Ok(dir) => dir,
        Err(error) => return TrayCheck::Failed(format!("{error:#}")),
    };
    if !dir.join(MARKER_FILE).is_file() {
        return TrayCheck::NotMarked;
    }
    match check(&dir, None, None) {
        Ok(checked) => match checked.outcome {
            CheckOutcome::Available { manifest, .. } => TrayCheck::Available {
                version: manifest.version,
                build: manifest.build,
            },
            _ => TrayCheck::Current {
                version: checked.local.version,
            },
        },
        Err(error) => TrayCheck::Failed(format!("{error:#}")),
    }
}

const RESULT_FILE: &str = "haas-upgrade-result.json";
const LOCK_FILE: &str = "haas-upgrade.lock";

/// What a tray install leaves next to hex.exe for the restarted Hex to
/// report: `updated`, `stale` (the channel moved or was already current
/// by the time the helper ran), or `failed` with the reason.
#[derive(Deserialize, Serialize)]
pub(crate) struct UpgradeResult {
    pub status: String,
    pub version: String,
    pub build: String,
    pub message: String,
}

fn write_result(dir: &Path, result: &UpgradeResult) {
    let Ok(text) = serde_json::to_string(result) else {
        return;
    };
    let partial = dir.join(format!("{RESULT_FILE}.tmp"));
    if fs::write(&partial, text).is_ok() {
        let _ = fs::rename(&partial, dir.join(RESULT_FILE));
    }
}

/// The result a tray install left behind, if any. Reading removes it, so
/// each result is reported once.
pub(crate) fn take_result() -> Option<UpgradeResult> {
    let dir = install_dir().ok()?;
    let path = dir.join(RESULT_FILE);
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_str(&text).ok()
}

/// The tray's install: wait for the GUI (the process that spawned this
/// helper) to exit, install like `--yes` would, record the outcome, and
/// start Hex again.
fn execute_tray(tray: TrayRun) -> Result<()> {
    let exe = std::env::current_exe().wrap_err("cannot locate the running hex.exe")?;
    let dir = exe
        .parent()
        .ok_or_else(|| eyre!("hex.exe has no parent folder"))?
        .to_path_buf();
    let result = tray_install(&tray, &dir, &exe);
    if tray.relaunch {
        if let Err(error) = spawn_relaunch(&dir) {
            message_box(
                &format!(
                    "The Haas update could not restart Hex: {error:#}. Start Hex from {} yourself.",
                    dir.display()
                ),
                true,
            );
            bail!("cannot restart Hex after the upgrade: {error:#}");
        }
    }
    if result.status == "failed" {
        bail!("{}", result.message);
    }
    Ok(())
}

fn tray_install(tray: &TrayRun, dir: &Path, exe: &Path) -> UpgradeResult {
    let failed = |message: String| UpgradeResult {
        status: "failed".to_owned(),
        version: String::new(),
        build: String::new(),
        message,
    };
    if let Err(message) = wait_for_exit(tray.wait_pid, Duration::from_secs(120)) {
        let result = failed(message);
        write_result(dir, &result);
        return result;
    }
    let _lock = match UpgradeLock::acquire(dir) {
        Ok(lock) => lock,
        Err(message) => {
            let result = failed(message);
            write_result(dir, &result);
            return result;
        }
    };
    // The result is written while the lock is held, so a competing
    // helper's result cannot slip in between the install and the write.
    let result = tray_install_locked(tray, dir, exe, &failed);
    write_result(dir, &result);
    result
}

fn tray_install_locked(
    tray: &TrayRun,
    dir: &Path,
    exe: &Path,
    failed: &impl Fn(String) -> UpgradeResult,
) -> UpgradeResult {
    // The same stale-exe cleanup as the CLI path.
    let stale = dir.join(OLD_EXE_FILE);
    if stale.is_file() && stale != exe {
        let _ = fs::remove_file(&stale);
    }
    let checked = match check(dir, None, None) {
        Ok(checked) => checked,
        Err(error) => return failed(format!("{error:#}")),
    };
    let (manifest, asset) = match &checked.outcome {
        CheckOutcome::UpToDate | CheckOutcome::ChannelOlder { .. } => {
            return UpgradeResult {
                status: "stale".to_owned(),
                version: checked.local.version.clone(),
                build: checked.local.build.clone(),
                message: "Hex was already up to date by the time the update ran.".to_owned(),
            };
        }
        CheckOutcome::Available { manifest, asset } => (manifest, asset),
    };
    if let Some(expect) = &tray.expect_build
        && expect != &manifest.build
    {
        return UpgradeResult {
            status: "stale".to_owned(),
            version: manifest.version.clone(),
            build: manifest.build.clone(),
            message: format!(
                "The {} channel moved to build {} after the check; nothing was installed. Check again from the tray.",
                checked.channel, manifest.build
            ),
        };
    }
    let scratch = std::env::temp_dir().join(format!("hex-haas-upgrade-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    let outcome = fs::create_dir_all(&scratch)
        .wrap_err("cannot create the upgrade scratch folder")
        .and_then(|()| {
            download_verify_and_swap(&checked.channel, &checked.local.version, asset, dir, exe, &scratch)
        });
    let _ = fs::remove_dir_all(&scratch);
    match outcome {
        Ok(()) => UpgradeResult {
            status: "updated".to_owned(),
            version: manifest.version.clone(),
            build: manifest.build.clone(),
            message: String::new(),
        },
        Err(error) => failed(format!("{error:#}")),
    }
}

/// Waits until `pid` exits. A pid that cannot be opened is already gone
/// (or not ours to watch); either way the files it held are free.
fn wait_for_exit(pid: u32, timeout: Duration) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the handle is closed before returning and nothing keeps it.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // Gone, or already on its way out: give its files a moment to
        // be released before the swap's lock preflight judges them.
        std::thread::sleep(Duration::from_secs(2));
        return Ok(());
    }
    let waited = unsafe { WaitForSingleObject(handle, timeout.as_millis() as u32) };
    unsafe { CloseHandle(handle) };
    match waited {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(format!(
            "Hex (process {pid}) did not exit within {} seconds; nothing was installed.",
            timeout.as_secs()
        )),
        other => Err(format!("waiting for Hex to exit failed ({other})")),
    }
}

fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the handle is closed before returning and nothing keeps it.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    unsafe { CloseHandle(handle) };
    waited == WAIT_TIMEOUT
}

/// Serializes tray installs into one folder. The lock file names its
/// owner's pid, so a crashed owner's lock is taken over, not stuck.
struct UpgradeLock(PathBuf);

impl UpgradeLock {
    fn acquire(dir: &Path) -> Result<Self, String> {
        let path = dir.join(LOCK_FILE);
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self(path));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let owner: Option<u32> = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse().ok());
                    match owner {
                        Some(pid) if process_alive(pid) => {
                            return Err(format!(
                                "another haas-upgrade (process {pid}) is already updating this install."
                            ));
                        }
                        _ => {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                Err(error) => {
                    return Err(format!("cannot take the upgrade lock: {error}"));
                }
            }
        }
        Err("cannot take the upgrade lock.".to_owned())
    }
}

impl Drop for UpgradeLock {
    fn drop(&mut self) {
        // Remove only our own lock: a taken-over lock is its new
        // owner's to drop.
        let ours = fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            == Some(std::process::id());
        if ours {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// Starts the (possibly just replaced) hex.exe in `dir`, detached, with
/// no console handles: the relaunched Hex is a fresh GUI start.
fn spawn_relaunch(dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    Command::new(dir.join("hex.exe"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .wrap_err("cannot start hex.exe")?;
    Ok(())
}

/// The helper's last-resort report: it has no console, and when even the
/// relaunch failed, no Hex will read the result file.
pub(crate) fn message_box(text: &str, error: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    };
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Hex"));
    let flags = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), flags);
    }
}
