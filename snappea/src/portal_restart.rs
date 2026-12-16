//! Restart `xdg-desktop-portal` so a changed `*-portals.conf` takes effect.
//!
//! Not every system runs systemd, so this tries, in order:
//!
//! 1. The user service manager, when one is running and has a portal service:
//!    `systemctl --user` (systemd), `dinitctl --user` (dinit) or
//!    `rc-service --user` (`OpenRC` user services).
//! 2. A D-Bus restart that works under any init system (runit, s6, sysvinit,
//!    `OpenRC`, dinit without a portal service, ...): ask the session bus which
//!    process owns `org.freedesktop.portal.Desktop` and stop it. A user
//!    supervisor (runit `sv`, s6, turnstile, ...) brings it straight back;
//!    otherwise the bus activates it again from its D-Bus service file.

use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use tokio::process::Command;
use zbus::fdo::DBusProxy;
use zbus::names::{BusName, WellKnownName};

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_UNIT: &str = "xdg-desktop-portal";
/// The frontend's executable name. Backends such as `xdg-desktop-portal-gtk`
/// share its 15-byte `/proc/<pid>/comm`, so compare the full `argv[0]`.
const PORTAL_EXE: &str = "xdg-desktop-portal";

/// Whether systemd is the running init, the same check as `sd_booted(3)`.
/// `systemctl` can be installed without systemd running (elogind, shims), and
/// then only fails slowly or confusingly.
fn systemd_booted() -> bool {
    std::path::Path::new("/run/systemd/system").is_dir()
}

/// Restart `xdg-desktop-portal`, logging rather than failing: the config
/// change has already been written, and a re-login applies it regardless.
pub async fn restart_xdg_desktop_portal() {
    let managers: &[(&str, &[&str])] = &[
        ("systemctl", &["--user", "restart", PORTAL_UNIT]),
        ("dinitctl", &["--user", "restart", PORTAL_UNIT]),
        ("rc-service", &["--user", PORTAL_UNIT, "restart"]),
    ];
    for &(manager, args) in managers {
        if manager == "systemctl" && !systemd_booted() {
            log::debug!("systemd is not running, skipping systemctl");
            continue;
        }
        let run = Command::new(manager).args(args).kill_on_drop(true).output();
        match tokio::time::timeout(Duration::from_secs(10), run).await {
            Ok(Ok(out)) if out.status.success() => {
                log::info!("xdg-desktop-portal restarted with {manager}");
                return;
            }
            Ok(Ok(out)) => log::debug!(
                "{manager} could not restart xdg-desktop-portal ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Ok(Err(e)) => log::debug!("{manager} not available: {e}"),
            Err(_) => log::debug!("{manager} timed out restarting xdg-desktop-portal"),
        }
    }

    match restart_via_dbus().await {
        Ok(()) => log::info!("xdg-desktop-portal restarted over D-Bus"),
        Err(e) => log::warn!(
            "could not restart xdg-desktop-portal: {e}; log out and back in to apply the change"
        ),
    }
}

async fn restart_via_dbus() -> Result<(), Box<dyn std::error::Error>> {
    let connection = zbus::Connection::session().await?;
    let bus = DBusProxy::new(&connection).await?;
    let name = BusName::try_from(PORTAL_BUS_NAME)?;

    match bus.get_connection_unix_process_id(name.clone()).await {
        Ok(pid) => {
            // Only ever signal the portal itself, never whatever else might
            // hold the name.
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))?;
            let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
            let exe = std::path::Path::new(std::ffi::OsStr::from_bytes(argv0))
                .file_name()
                .unwrap_or_default();
            if exe != PORTAL_EXE {
                return Err(format!(
                    "{PORTAL_BUS_NAME} is owned by {exe:?} (pid {pid}), not {PORTAL_EXE}"
                )
                .into());
            }
            let pid = libc::pid_t::try_from(pid)?;
            // SAFETY: kill(2) has no memory-safety preconditions.
            if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }

            // Wait for the old instance to let go of the name, or the bus
            // would treat the activation below as already satisfied. A user
            // supervisor (runit, s6, dinit, ...) may respawn it faster than
            // this polls, so a new owner counts as done too.
            let old_pid = pid;
            let mut gone = false;
            for _ in 0..50 {
                match bus.get_connection_unix_process_id(name.clone()).await {
                    Err(zbus::fdo::Error::NameHasNoOwner(_)) => {
                        gone = true;
                        break;
                    }
                    Ok(owner) if libc::pid_t::try_from(owner).ok() != Some(old_pid) => {
                        log::debug!("xdg-desktop-portal respawned as pid {owner}");
                        gone = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e.into()),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if !gone {
                return Err("xdg-desktop-portal did not exit within 5 seconds".into());
            }
        }
        // Not running: it will read the new config whenever it next starts,
        // but start it now so the change is live straight away.
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => {}
        Err(e) => return Err(e.into()),
    }

    // A service manager or supervisor may already have brought it back.
    if !bus.name_has_owner(name).await? {
        bus.start_service_by_name(WellKnownName::try_from(PORTAL_BUS_NAME)?, 0)
            .await?;
    }
    Ok(())
}
