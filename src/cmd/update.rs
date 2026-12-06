//! `octoscode update` — install-method-aware updater (design §A).
//!
//! Behavior by detected [`InstallMethod`]:
//! - **cargo-dist installer** (receipt present): self-update in place via
//!   axoupdater (only when the `update` feature is on; otherwise advise the
//!   one-line installer).
//! - **Homebrew / npm / cargo**: print the exact package-manager command and
//!   exit `3` — we never clobber a binary another tool owns.
//!
//! **Prerelease channels (`--prerelease`).** Stable and prerelease live on
//! SEPARATE channels so opting into rc builds never disturbs a stable install:
//! - **cargo-dist installer**: resolves the latest prerelease tag, then
//!   self-updates in place to that exact tag. Treating this as a channel target
//!   allows an intentional stable-to-RC switch even though SemVer ranks the
//!   stable release higher.
//! - **npm**: prereleases publish under the `next` dist-tag, so
//!   `@octos-org/octoscode@next` is the latest rc while a bare install / `@latest`
//!   stay stable. `--prerelease` prints `npm install -g @octos-org/octoscode@next`.
//! - **Homebrew**: prereleases are a SEPARATE `octoscode-dev` formula in this
//!   repo's tap; stable `octoscode` is untouched. `--prerelease` prints
//!   `brew install octos-org/octoscode/octoscode-dev`.
//! - **cargo install / unknown**: no rc-specific channel — `--prerelease` points
//!   at the universal npm `@next` channel (or the shell installer).
//!
//! `--check` is install-method-agnostic: it queries the latest GitHub release
//! for `octos-org/octoscode` (prereleases included with `--prerelease`), compares
//! to the compiled-in `CARGO_PKG_VERSION`, prints the result — with the
//! channel-appropriate upgrade command — and exits `10` (update available) or
//! `0` (current).
//!
//! Exit codes (design §A.4): `0` success/up-to-date · `10` update available
//! (scriptable, `--check`) · `3` "can't self-update here, run this" · `1` hard
//! error. The caller (`main`) maps the returned [`UpdateOutcome`] to a process
//! exit code.

use eyre::{Result, WrapErr, eyre};
use semver::Version;

#[cfg(feature = "update")]
use axoupdater::UpdateRequest;

use super::github;
#[cfg(feature = "update")]
use super::github::GITHUB_REPO;
use super::install_method::{InstallMethod, detect};

/// Universal prerelease-install fallback. npm's `next` dist-tag works no matter
/// how octoscode was originally installed, so it is what we advertise for
/// methods with no dedicated prerelease channel of their own (cargo install,
/// unknown). See [`advertised_command`].
const PRERELEASE_NPM_FALLBACK: &str = "npm install -g @octos-org/octoscode@next";

/// Parsed `octoscode update` flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateArgs {
    /// Only report whether an update is available; never mutate.
    pub check: bool,
    /// Target a specific semantic version.
    pub version: Option<String>,
    /// Target a specific release tag.
    pub tag: Option<String>,
    /// Allow prerelease targets.
    pub prerelease: bool,
    /// Re-install even if already current.
    pub force: bool,
    /// Skip the interactive confirmation.
    pub yes: bool,
    /// Emit machine-readable JSON.
    pub json: bool,
}

/// Outcome of running `update`, mapped to a process exit code by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Up to date, or a self-update completed successfully.
    Success,
    /// An update is available (`--check` only).
    UpdateAvailable,
    /// Can't self-update here; the correct command was printed.
    DeferredToPackageManager,
}

impl UpdateOutcome {
    /// The process exit code for this outcome (design §A.4).
    pub fn exit_code(self) -> i32 {
        match self {
            UpdateOutcome::Success => 0,
            UpdateOutcome::UpdateAvailable => 10,
            UpdateOutcome::DeferredToPackageManager => 3,
        }
    }
}

/// Entry point for `octoscode update`.
pub fn run(args: UpdateArgs) -> Result<UpdateOutcome> {
    let method = detect();
    let current = current_version()?;

    if args.check {
        return run_check(&args, &method, &current);
    }

    match method {
        InstallMethod::CargoDistInstaller => self_update(&args, &current),
        _ => {
            defer_to_package_manager(&method, &args);
            Ok(UpdateOutcome::DeferredToPackageManager)
        }
    }
}

/// `--check`: query GitHub for the latest release, compare, print, exit 10/0.
fn run_check(
    args: &UpdateArgs,
    method: &InstallMethod,
    current: &Version,
) -> Result<UpdateOutcome> {
    let Some(latest) = github::latest_release(args.prerelease)
        .wrap_err("failed to query the latest octoscode release from GitHub")?
    else {
        // No releases published yet — nothing to compare against; not an error.
        if args.json {
            let payload = serde_json::json!({
                "current_version": current.to_string(),
                "latest_version": serde_json::Value::Null,
                "latest_tag": serde_json::Value::Null,
                "update_available": false,
                "install_method": method.id(),
                "upgrade_command": advertised_command(method, args.prerelease),
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            if args.prerelease {
                println!("octoscode {current} — no published prereleases found yet.");
            } else {
                println!("octoscode {current} — no published releases found yet.");
            }
        }
        return Ok(UpdateOutcome::Success);
    };
    let latest_version = parse_version(&latest.tag)
        .ok_or_else(|| eyre!("could not parse latest release tag `{}`", latest.tag))?;

    let newer = is_update_available(current, &latest_version, args.prerelease);
    if args.json {
        let payload = serde_json::json!({
            "current_version": current.to_string(),
            "latest_version": latest_version.to_string(),
            "latest_tag": latest.tag,
            "update_available": newer,
            "install_method": method.id(),
            "upgrade_command": advertised_command(method, args.prerelease),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if newer && args.prerelease {
        println!(
            "Prerelease channel target: {current} -> {latest_version} (tag {})",
            latest.tag
        );
        print_method_hint(method, true);
    } else if newer {
        println!(
            "Update available: {current} -> {latest_version} (tag {})",
            latest.tag
        );
        print_method_hint(method, args.prerelease);
    } else if args.prerelease {
        println!("octoscode {current} is up to date on the prerelease channel.");
    } else {
        println!("octoscode {current} is up to date (latest is {latest_version}).");
    }

    Ok(if newer {
        UpdateOutcome::UpdateAvailable
    } else {
        UpdateOutcome::Success
    })
}

/// The upgrade command to advertise for `method`, honoring the requested
/// channel. This is the single source of truth for the `--check` /
/// `defer_to_package_manager` `upgrade_command` field and hints, so they always
/// track the channel the user asked for:
/// - **stable** (`prerelease == false`): the method's stable
///   [`InstallMethod::upgrade_command`] (`None` only for the self-updating
///   cargo-dist installer, which upgrades in place).
/// - **prerelease** (`prerelease == true`): the method's own prerelease channel
///   ([`InstallMethod::prerelease_upgrade_command`]) when it has one; otherwise
///   the universal npm `@next` fallback — except the self-updating installer,
///   which stays `None` because it self-updates via `update --prerelease`.
fn advertised_command(method: &InstallMethod, prerelease: bool) -> Option<String> {
    if prerelease {
        if method.is_self_updating() {
            // Upgrades in place; there is no package-manager command to print.
            return None;
        }
        return Some(
            method
                .prerelease_upgrade_command()
                .unwrap_or_else(|| PRERELEASE_NPM_FALLBACK.to_string()),
        );
    }
    method.upgrade_command().map(str::to_string)
}

/// Print the install-method-appropriate upgrade hint (used by `--check`),
/// honoring `--prerelease` so the hint names the prerelease channel.
fn print_method_hint(method: &InstallMethod, prerelease: bool) {
    match advertised_command(method, prerelease) {
        Some(cmd) if prerelease => {
            println!(
                "  To move to the latest prerelease ({}):\n    {cmd}",
                method.label()
            );
        }
        Some(cmd) => println!("  To upgrade ({}):\n    {cmd}", method.label()),
        None if prerelease => {
            println!(
                "  Run `octoscode update --prerelease` to self-update to the latest prerelease."
            )
        }
        None => println!("  Run `octoscode update` to upgrade in place."),
    }
}

/// Print the package-manager command for a non-self-updating install (exit 3).
fn defer_to_package_manager(method: &InstallMethod, args: &UpdateArgs) {
    if args.prerelease {
        defer_to_prerelease_channel(method, args);
        return;
    }
    let cmd = method.upgrade_command().unwrap_or("");
    if args.json {
        let payload = serde_json::json!({
            "install_method": method.id(),
            "self_update": false,
            "upgrade_command": cmd,
            "message": "octoscode was not installed by the self-updating installer; \
        run the command above with your package manager",
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
        return;
    }

    println!(
        "octoscode was installed via {}. Self-update is disabled for this build.",
        method.label()
    );
    if matches!(method, InstallMethod::CargoRegistry) {
        println!("To upgrade, run:\n    {cmd}");
        println!("(tip: `cargo install cargo-update` then `cargo install-update octoscode`)");
    } else {
        println!("To upgrade, run:\n    {cmd}");
    }
}

/// Prerelease variant of [`defer_to_package_manager`]: point the user at the
/// method's prerelease channel — npm's `@next` dist-tag or the `octoscode-dev`
/// brew formula — or, for methods without one, at the universal npm `@next`
/// fallback plus the shell installer. The JSON `upgrade_command` always reflects
/// the prerelease channel so scripts can act on it.
fn defer_to_prerelease_channel(method: &InstallMethod, args: &UpdateArgs) {
    // `defer_*` is only reached for non-self-updating methods, so this is always
    // `Some` (the method's own channel, or the npm `@next` fallback).
    let cmd = advertised_command(method, true);
    if args.json {
        let payload = serde_json::json!({
            "install_method": method.id(),
            "self_update": false,
            "prerelease": true,
            "upgrade_command": cmd,
            "message": "prerelease channel — install from npm @next \
        (@octos-org/octoscode@next) or the octoscode-dev Homebrew formula",
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
        return;
    }

    match method.prerelease_upgrade_command() {
        Some(channel_cmd) => println!(
            "octoscode was installed via {}. To track the prerelease channel, run:\n    {channel_cmd}",
            method.label()
        ),
        None => println!(
            "A prerelease isn't available via {}. Install a prerelease with the shell \
installer or npm @next:\n    {PRERELEASE_NPM_FALLBACK}",
            method.label()
        ),
    }
}

/// Self-update path for the cargo-dist installer method.
#[cfg(feature = "update")]
fn self_update(args: &UpdateArgs, current: &Version) -> Result<UpdateOutcome> {
    use axoupdater::AxoUpdater;

    let mut updater = AxoUpdater::new_for("octoscode");
    updater
        .load_receipt()
        .wrap_err("cargo-dist install receipt not found; cannot self-update")?;

    // Honor OCTOSCODE_GITHUB_TOKEN so rate-limited / private-repo machines don't
    // fail. axoupdater 0.6.9 exposes the public `set_github_token`, so feed the
    // same token the GitHub client uses (no need to mutate process env).
    if let Some(tok) = super::github::token() {
        updater.set_github_token(&tok);
    }

    // In JSON mode, suppress the underlying installer's stdout/stderr chatter so
    // the emitted JSON object is the only thing on stdout (mirrors how `--check`
    // keeps its JSON clean).
    if args.json {
        updater.disable_installer_output();
    }

    // Pin the running version so axoupdater can decide whether an update is
    // needed (the receipt's recorded version may lag a manual swap).
    if let Ok(v) = axoupdater::Version::parse(&current.to_string()) {
        let _ = updater.set_current_version(v);
    }

    // `LatestMaybePrerelease` still selects by SemVer, so a stable 0.3.0 masks
    // 0.3.0-rc.8 and makes an explicit channel switch look "up to date". Resolve
    // the prerelease channel ourselves and use SpecificTag semantics instead:
    // axoupdater then updates whenever the target differs, including a deliberate
    // stable-to-RC downgrade, without reinstalling the same RC every time.
    let prerelease_tag = if args.version.is_none() && args.tag.is_none() && args.prerelease {
        let Some(release) = github::latest_release(true)
            .wrap_err("failed to query the latest octoscode prerelease from GitHub")?
        else {
            if args.json {
                print_self_update_json(false, &current.to_string(), None);
            } else {
                println!("octoscode {current} — no published prereleases found yet.");
            }
            return Ok(UpdateOutcome::Success);
        };
        Some(release.tag)
    } else {
        None
    };
    let specifier = update_request(args, prerelease_tag.as_deref());
    updater.configure_version_specifier(specifier);
    updater.always_update(args.force);

    // Pre-flight confirmation (skipped with --yes, in --json mode, or when not a
    // TTY). JSON callers are non-interactive and combine with --yes anyway.
    if !args.yes && !args.json && is_tty() {
        let needed = updater
            .is_update_needed_sync()
            .wrap_err("failed to check whether an update is available")?;
        if !needed && !args.force {
            println!("octoscode {current} is already up to date.");
            return Ok(UpdateOutcome::Success);
        }
        println!("About to self-update octoscode from {current} (source: {GITHUB_REPO}).");
        if !confirm("Proceed? [y/N] ")? {
            println!("Aborted.");
            return Ok(UpdateOutcome::Success);
        }
    }

    match updater
        .run_sync()
        .wrap_err("self-update failed (prefix may be unwritable; never sudo-escalate)")?
    {
        Some(result) => {
            let old_version = result
                .old_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| current.to_string());
            if args.json {
                print_self_update_json(true, &old_version, Some(&result.new_version.to_string()));
            } else {
                println!(
                    "Updated octoscode {} -> {} (tag {}).",
                    old_version, result.new_version, result.new_version_tag,
                );
            }
            // In --json mode, suppress the codesign *success* notice so stdout
            // stays a single valid JSON document; errors still go to stderr.
            codesign_after_swap(result.install_prefix.as_std_path(), args.json);
            Ok(UpdateOutcome::Success)
        }
        None => {
            if args.json {
                print_self_update_json(false, &current.to_string(), None);
            } else {
                println!("octoscode {current} is already up to date.");
            }
            Ok(UpdateOutcome::Success)
        }
    }
}

/// Emit the machine-readable result of a self-update attempt. When no update
/// happened, `new_version` is `None` and `old_version` doubles as the current
/// version so consumers always see the running version.
#[cfg(feature = "update")]
fn print_self_update_json(updated: bool, old_version: &str, new_version: Option<&str>) {
    let payload = serde_json::json!({
        "updated": updated,
        "old_version": old_version,
        "new_version": new_version,
        "install_method": InstallMethod::CargoDistInstaller.id(),
    });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        println!("{text}");
    }
}

/// Advisor-only self-update when the `update` feature is compiled out: detect
/// + print the one-line installer command (matches rustup's `no-self-update`).
#[cfg(not(feature = "update"))]
fn self_update(args: &UpdateArgs, current: &Version) -> Result<UpdateOutcome> {
    let upgrade_command = InstallMethod::Unknown.upgrade_command();
    if args.json {
        let payload = serde_json::json!({
            "current": current.to_string(),
            "outcome": "deferred_to_package_manager",
            "update_feature_enabled": false,
            "upgrade_command": upgrade_command,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        println!(
            "octoscode {current} was installed by the cargo-dist installer, but this build was \
compiled without in-place self-update (`update` feature off)."
        );
        if let Some(cmd) = upgrade_command {
            println!("To upgrade, re-run the installer:\n    {cmd}");
        }
    }
    Ok(UpdateOutcome::DeferredToPackageManager)
}

/// macOS: re-codesign the swapped binary so Gatekeeper does not SIGKILL it on
/// Sequoia (replacing the bit-pattern invalidates the prior signature even when
/// bit-identical). No-op on other platforms / on signing failure (best effort).
///
/// `quiet` suppresses the *success* notice (printed to stdout) so a `--json`
/// self-update keeps stdout a single valid JSON document; failures are always
/// reported on stderr regardless.
#[cfg(feature = "update")]
fn codesign_after_swap(install_prefix: &std::path::Path, quiet: bool) {
    #[cfg(target_os = "macos")]
    {
        let binary = install_prefix.join("bin").join("octoscode");
        let target = if binary.exists() {
            binary
        } else {
            install_prefix.join("octoscode")
        };
        if !target.exists() {
            return;
        }
        let status = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&target)
            .status();
        match status {
            Ok(s) if s.success() => {
                if !quiet {
                    println!(
                        "Re-signed {} (ad-hoc) for macOS Gatekeeper.",
                        target.display()
                    );
                }
            }
            _ => eprintln!(
                "warning: could not re-codesign {}; if it is SIGKILLed, run: \
codesign --force --sign - {}",
                target.display(),
                target.display()
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = install_prefix;
        let _ = quiet;
    }
}

/// The compiled-in version of this binary.
fn current_version() -> Result<Version> {
    parse_version(env!("CARGO_PKG_VERSION"))
        .ok_or_else(|| eyre!("invalid CARGO_PKG_VERSION `{}`", env!("CARGO_PKG_VERSION")))
}

/// Parse a version string, tolerating a leading `v` (release tags are `vX.Y.Z`).
pub fn parse_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim().trim_start_matches('v');
    Version::parse(trimmed).ok()
}

/// Whether `candidate` is strictly newer than `current` (semver order).
pub fn is_newer(current: &Version, candidate: &Version) -> bool {
    candidate > current
}

/// Whether the selected channel has a different target. Stable updates retain
/// normal SemVer ordering; an explicit prerelease channel tracks its resolved
/// tag even when moving from a stable release to its lower-precedence RC.
fn is_update_available(current: &Version, candidate: &Version, prerelease_channel: bool) -> bool {
    if prerelease_channel {
        candidate != current
    } else {
        is_newer(current, candidate)
    }
}

#[cfg(feature = "update")]
fn update_request(args: &UpdateArgs, prerelease_tag: Option<&str>) -> UpdateRequest {
    match (&args.version, &args.tag, args.prerelease) {
        (Some(version), _, _) => UpdateRequest::SpecificVersion(version.clone()),
        (_, Some(tag), _) => UpdateRequest::SpecificTag(tag.clone()),
        (_, _, true) => UpdateRequest::SpecificTag(
            prerelease_tag
                .expect("the prerelease channel is resolved before configuring axoupdater")
                .to_string(),
        ),
        _ => UpdateRequest::Latest,
    }
}

#[cfg(feature = "update")]
fn is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

#[cfg(feature = "update")]
fn confirm(prompt: &str) -> Result<bool> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .wrap_err("failed to read confirmation")?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions_with_and_without_v_prefix() {
        assert_eq!(parse_version("1.2.3").unwrap(), Version::new(1, 2, 3));
        assert_eq!(parse_version("v1.2.3").unwrap(), Version::new(1, 2, 3));
        assert_eq!(parse_version("  v0.1.1 ").unwrap(), Version::new(0, 1, 1));
        assert!(parse_version("not-a-version").is_none());
    }

    #[test]
    fn is_newer_follows_semver_ordering() {
        let a = Version::new(0, 1, 1);
        assert!(is_newer(&a, &Version::new(0, 1, 2)));
        assert!(is_newer(&a, &Version::new(0, 2, 0)));
        assert!(is_newer(&a, &Version::new(1, 0, 0)));
        assert!(!is_newer(&a, &Version::new(0, 1, 1)));
        assert!(!is_newer(&a, &Version::new(0, 1, 0)));
        assert!(!is_newer(&a, &Version::new(0, 0, 9)));
    }

    #[test]
    fn prerelease_is_older_than_its_release() {
        // 0.2.0-rc.1 < 0.2.0 by semver precedence.
        let rc = parse_version("0.2.0-rc.1").unwrap();
        let rel = Version::new(0, 2, 0);
        assert!(is_newer(&rc, &rel));
        assert!(!is_newer(&rel, &rc));
    }

    #[test]
    fn prerelease_channel_switch_is_available_from_the_matching_stable() {
        let stable = parse_version("0.3.0").unwrap();
        let rc = parse_version("0.3.0-rc.8").unwrap();

        assert!(!is_newer(&stable, &rc), "SemVer ranks the RC below stable");
        assert!(is_update_available(&stable, &rc, true));
        assert!(!is_update_available(&stable, &rc, false));
        assert!(!is_update_available(&rc, &rc, true));
    }

    #[test]
    fn dotted_rc_numbers_advance_in_numeric_order() {
        let rc9 = parse_version("v0.3.0-rc.9").unwrap();
        let rc10 = parse_version("v0.3.0-rc.10").unwrap();
        let rc11 = parse_version("v0.3.0-rc.11").unwrap();
        assert!(is_update_available(&rc9, &rc10, true));
        assert!(is_update_available(&rc10, &rc11, true));
        assert!(!is_update_available(&rc11, &rc11, true));
    }

    #[cfg(feature = "update")]
    #[test]
    fn prerelease_channel_uses_specific_tag_semantics() {
        let args = UpdateArgs {
            prerelease: true,
            ..UpdateArgs::default()
        };

        match update_request(&args, Some("v0.3.0-rc.11")) {
            UpdateRequest::SpecificTag(tag) => assert_eq!(tag, "v0.3.0-rc.11"),
            _ => panic!("prerelease channel must resolve to a specific tag"),
        }
    }

    #[test]
    fn outcome_exit_codes_match_design() {
        assert_eq!(UpdateOutcome::Success.exit_code(), 0);
        assert_eq!(UpdateOutcome::UpdateAvailable.exit_code(), 10);
        assert_eq!(UpdateOutcome::DeferredToPackageManager.exit_code(), 3);
    }

    #[test]
    fn per_method_commands_are_stable() {
        // Guards the exact strings the update advisor prints.
        assert_eq!(
            InstallMethod::Homebrew.upgrade_command().unwrap(),
            "brew update && brew upgrade octos-org/octoscode/octoscode"
        );
        assert_eq!(
            InstallMethod::Npm.upgrade_command().unwrap(),
            "npm update -g @octos-org/octoscode"
        );
        assert_eq!(
            InstallMethod::CargoRegistry.upgrade_command().unwrap(),
            "cargo install octoscode --force"
        );
    }

    #[test]
    fn advertised_command_reflects_requested_channel() {
        // npm: stable follows `latest`; prerelease pins `@next`.
        assert_eq!(
            advertised_command(&InstallMethod::Npm, false).as_deref(),
            Some("npm update -g @octos-org/octoscode")
        );
        assert_eq!(
            advertised_command(&InstallMethod::Npm, true).as_deref(),
            Some("npm install -g @octos-org/octoscode@next")
        );
        // Homebrew: stable formula vs. the separate dev formula.
        assert_eq!(
            advertised_command(&InstallMethod::Homebrew, false).as_deref(),
            Some("brew update && brew upgrade octos-org/octoscode/octoscode")
        );
        assert_eq!(
            advertised_command(&InstallMethod::Homebrew, true).as_deref(),
            Some("brew install octos-org/octoscode/octoscode-dev")
        );
    }

    #[test]
    fn advertised_command_prerelease_falls_back_to_npm_next() {
        // Methods with no dedicated prerelease channel advertise npm `@next`
        // (the universal opt-in that works regardless of the install method).
        for m in [
            InstallMethod::CargoRegistry,
            InstallMethod::CargoGit,
            InstallMethod::Unknown,
        ] {
            assert_eq!(
                advertised_command(&m, true).as_deref(),
                Some(PRERELEASE_NPM_FALLBACK),
                "{} prerelease should fall back to npm @next",
                m.id()
            );
        }
    }

    #[test]
    fn advertised_command_cargo_dist_is_self_update_both_channels() {
        // The self-updating installer never prints a package-manager command;
        // it upgrades in place (stable via `update`, rc via `update --prerelease`).
        assert!(advertised_command(&InstallMethod::CargoDistInstaller, false).is_none());
        assert!(advertised_command(&InstallMethod::CargoDistInstaller, true).is_none());
    }

    #[test]
    fn advertised_command_stable_matches_upgrade_command() {
        // Stable path is unchanged: `advertised_command(_, false)` is exactly the
        // method's stable `upgrade_command()` for every method.
        for m in [
            InstallMethod::CargoDistInstaller,
            InstallMethod::Homebrew,
            InstallMethod::Npm,
            InstallMethod::CargoRegistry,
            InstallMethod::CargoGit,
            InstallMethod::Unknown,
        ] {
            assert_eq!(
                advertised_command(&m, false).as_deref(),
                m.upgrade_command(),
                "stable advertised command must equal upgrade_command() for {}",
                m.id()
            );
        }
    }
}
