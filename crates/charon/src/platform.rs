//! Every OS-specific call lives here.

/// Binds a non-blocking UDP socket. On Windows the bind is exclusive, so a GCS starting later gets "port in use"
/// instead of silently sharing the port.
pub fn bind_udp_exclusive(addr: std::net::SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    let sock = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, None)?;
    #[cfg(windows)]
    exclusive(&sock)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

#[cfg(windows)]
fn exclusive(sock: &socket2::Socket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt};
    let on: i32 = 1;
    let rc = unsafe {
        setsockopt(sock.as_raw_socket() as _, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, &on as *const i32 as *const u8, 4)
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Charon's own folder for its config and recordings: `%APPDATA%\\Charon`, `~/Library/Application Support/Charon`,
/// or `$XDG_CONFIG_HOME/charon` (`~/.config/charon`). `CHARON_HOME` overrides it.
pub fn data_dir() -> std::path::PathBuf {
    use std::{env::var_os, path::PathBuf};
    if let Some(dir) = var_os("CHARON_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = || PathBuf::from(var_os("HOME").or_else(|| var_os("USERPROFILE")).unwrap_or_else(|| ".".into()));
    if cfg!(windows) {
        var_os("APPDATA").map_or_else(|| home().join("AppData").join("Roaming"), PathBuf::from).join("Charon")
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support").join("Charon")
    } else {
        var_os("XDG_CONFIG_HOME")
            .filter(|d| !d.is_empty())
            .map_or_else(|| home().join(".config"), PathBuf::from)
            .join("charon")
    }
}
