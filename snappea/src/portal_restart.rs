//! Restart `xdg-desktop-portal` so a changed `*-portals.conf` takes effect.
//!
//! Not every system runs systemd, so this tries, in order:
//!
//! 1. `systemctl --user restart xdg-desktop-portal` (systemd).
//! 2. `dinitctl --user restart xdg-desktop-portal` (dinit, when the portal is
//!    a dinit user service).
//! 3. A D-Bus restart that works under any init system (OpenRC, runit, s6,
//!    dinit without a portal service, ...): ask the session bus which process
//!    owns `org.freedesktop.portal.Desktop`, stop it, then have the bus
//!    activate it again from its D-Bus service file.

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

/// Restart `xdg-desktop-portal`, logging rather than failing: the config
/// change has already been written, and a re-login applies it regardless.
pub async fn restart_xdg_desktop_portal() {
    for (manager, args) in [
        ("systemctl", ["--user", "restart", PORTAL_UNIT]),
        ("dinitctl", ["--user", "restart", PORTAL_UNIT]),
    ] {
        match Command::new(manager).args(args).output().await {
            Ok(out) if out.status.success() => {
                log::info!("xdg-desktop-portal restarted with {manager}");
                return;
            }
            Ok(out) => log::debug!(
                "{manager} could not restart xdg-desktop-portal ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => log::debug!("{manager} not available: {e}"),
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
            // would treat the activation below as already satisfied.
            let mut released = false;
            for _ in 0..50 {
                if !bus.name_has_owner(name.clone()).await? {
                    released = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if !released {
                return Err("xdg-desktop-portal did not exit within 5 seconds".into());
            }
        }
        // Not running: it will read the new config whenever it next starts,
        // but start it now so the change is live straight away.
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => {}
        Err(e) => return Err(e.into()),
    }

    // A service manager (systemd, dinit) may already have brought it back.
    if !bus.name_has_owner(name).await? {
        bus.start_service_by_name(WellKnownName::try_from(PORTAL_BUS_NAME)?, 0)
            .await?;
    }
    Ok(())
}
