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
