//! The local pipe between the service and its clients: a Unix socket with mode 0600 in Charon's data folder, or
//! a Windows named pipe that only the same user may open and that refuses remote clients.

use std::path::Path;

use tokio::io::{AsyncRead, AsyncWrite};

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}
pub type Stream = Box<dyn Duplex>;

/// The pipe that belongs to a data folder: `<dir>/charon.sock`, or on Windows a pipe named after the folder, so
/// two services with different folders don't meet.
pub fn name(dir: &Path) -> String {
    if cfg!(windows) {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a: the same in every build, unlike std's hasher
        for b in dir.to_string_lossy().to_lowercase().bytes() {
            hash = (hash ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        format!(r"\\.\pipe\charon-{hash:016x}")
    } else {
        dir.join("charon.sock").to_string_lossy().into_owned()
    }
}

pub use imp::{Listener, bind, connect};

#[cfg(unix)]
mod imp {
    use super::Stream;
    use std::{
        fs, io,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };
    use tokio::net::{UnixListener, UnixStream};

    pub struct Listener {
        inner: UnixListener,
        path: PathBuf,
        /// Held for as long as the service runs; the system lets go of it when the process ends, however it ends.
        _lock: fs::File,
    }

    pub fn bind(name: &str) -> io::Result<Listener> {
        use std::os::fd::AsRawFd;
        let path = Path::new(name);
        // the lock says who owns the folder: two services starting at once over a socket left by a crash would
        // otherwise both remove it and both bind
        let lock = fs::File::options().create(true).truncate(false).write(true).open(path.with_extension("lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "a Charon service is already running"));
        }
        if path.exists() {
            fs::remove_file(path)?;
        }
        // nobody else may connect in the moment between bind and chmod either
        let old = unsafe { libc::umask(0o177) };
        let inner = UnixListener::bind(path);
        unsafe { libc::umask(old) };
        let inner = inner?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(Listener { inner, path: path.to_owned(), _lock: lock })
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<Stream> {
            let (s, _) = self.inner.accept().await?;
            Ok(Box::new(s))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub async fn connect(name: &str) -> io::Result<Stream> {
        Ok(Box::new(UnixStream::connect(name).await?))
    }
}

#[cfg(windows)]
mod imp {
    use super::Stream;
    use std::{ffi::c_void, io, ptr, time::Duration};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// The current user's SID as a string (`S-1-5-21-...`).
    fn user_sid() -> io::Result<String> {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
            CloseHandle(token);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s: *mut u16 = ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut s) == 0 {
                return Err(io::Error::last_os_error());
            }
            let n = (0..).take_while(|&i| *s.add(i) != 0).count();
            let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(out)
        }
    }

    /// A security descriptor granting the current user, and nobody else, access.
    struct UserOnly(PSECURITY_DESCRIPTOR);
    unsafe impl Send for UserOnly {}
    unsafe impl Sync for UserOnly {}

    impl UserOnly {
        fn new() -> io::Result<Self> {
            let sddl = wide(&format!("D:P(A;;GA;;;{})", user_sid()?));
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(sd))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for UserOnly {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    pub struct Listener {
        name: String,
        sd: UserOnly,
        next: NamedPipeServer,
    }

    fn create(name: &str, sd: &UserOnly, first: bool) -> io::Result<NamedPipeServer> {
        let mut sa = sd.attributes();
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, &mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void)
        }
    }

    pub fn bind(name: &str) -> io::Result<Listener> {
        let sd = UserOnly::new()?;
        let next = create(name, &sd, true).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(io::ErrorKind::AddrInUse, "a Charon service is already running")
            } else {
                e
            }
        })?;
        Ok(Listener { name: name.to_owned(), sd, next })
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<Stream> {
            self.next.connect().await?;
            let fresh = create(&self.name, &self.sd, false)?;
            Ok(Box::new(std::mem::replace(&mut self.next, fresh)))
        }
    }

    pub async fn connect(name: &str) -> io::Result<Stream> {
        let mut tries = 0;
        loop {
            match ClientOptions::new().open(name) {
                Ok(c) => return Ok(Box::new(c)),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && tries < 100 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_service_per_folder_even_over_a_socket_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let name = name(dir.path());
        // what a crashed service leaves: a socket file nobody listens on
        drop(std::os::unix::net::UnixListener::bind(&name).unwrap());
        let first = bind(&name).unwrap();
        let second = bind(&name).map(|_| ()).unwrap_err();
        assert_eq!(second.kind(), std::io::ErrorKind::AddrInUse);
        connect(&name).await.expect("the first one still answers");
        drop(first);
        bind(&name).expect("free again once it stopped");
    }
}
