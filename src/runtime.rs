use crate::{
    daemon,
    kernel::{Fault, Kind, Principal, Result},
    wire::{self, Id, Role},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufReader, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const START_TIMEOUT: Duration = Duration::from_secs(2);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const LOCK_FD: &str = "AGENT_POST_LOCK_FD";

#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub socket: PathBuf,
    identity: String,
}

impl Paths {
    pub fn load() -> Result<Self> {
        let home = env::var_os("AGENT_POST_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::data_dir().map(|base| base.join("agent-post")))
            .ok_or_else(|| Fault::usage("Set AGENT_POST_HOME to an absolute state directory."))?;
        if !home.is_absolute() {
            return Err(Fault::usage("AGENT_POST_HOME must be an absolute path."));
        }
        let home = normalized(&home)?;
        let identity = format!("{:x}", Sha256::digest(home.as_os_str().as_bytes()));
        let runtime = env::var_os("AGENT_POST_RUNTIME_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/ap-{}-{}", euid(), &identity[..16])));
        if !runtime.is_absolute() {
            return Err(Fault::usage(
                "AGENT_POST_RUNTIME_DIR must be an absolute path.",
            ));
        }
        let socket = normalized(&runtime)?.join("post.sock");
        if socket.as_os_str().as_bytes().len() >= 104 {
            return Err(Fault::usage(
                "Use a shorter AGENT_POST_RUNTIME_DIR so post.sock fits in a Unix socket address.",
            ));
        }
        Ok(Self {
            home,
            socket,
            identity,
        })
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    pub fn ensure_home(&self) -> Result<()> {
        private_dir(&self.home)
    }

    pub fn private_subdir(&self, relative: &str) -> Result<PathBuf> {
        self.ensure_home()?;
        let mut at = self.home.clone();
        for segment in relative.split('/') {
            if segment.is_empty()
                || !segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(Fault::usage("Invalid state directory component."));
            }
            at.push(segment);
            private_dir(&at)?;
        }
        Ok(at)
    }

    fn runtime(&self) -> &Path {
        self.socket.parent().expect("socket has a parent")
    }

    pub fn connect_existing(&self) -> Result<Option<UnixStream>> {
        match UnixStream::connect(&self.socket) {
            Ok(socket) => {
                if peer_uid(&socket).map_err(runtime_fault)? != euid() {
                    return Err(Fault::new(
                        Kind::PermissionDenied,
                        "The daemon socket peer is owned by a different user.",
                    ));
                }
                Ok(Some(socket))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(runtime_fault(error)),
        }
    }

    pub fn connect(&self) -> Result<UnixStream> {
        if let Some(socket) = self.connect_existing()? {
            return Ok(socket);
        }
        self.ensure_home()?;
        private_dir(self.runtime())?;
        let deadline = Instant::now() + START_TIMEOUT;
        let lock = self.open_lock()?;
        loop {
            if let Some(socket) = self.connect_existing()? {
                return Ok(socket);
            }
            if try_lock(&lock)? {
                break;
            }
            if Instant::now() >= deadline {
                return Err(locked());
            }
            thread::sleep(Duration::from_millis(10));
        }
        if let Some(socket) = self.connect_existing()? {
            return Ok(socket);
        }
        let exe = env::current_exe().map_err(runtime_fault)?;
        let fd = lock.as_raw_fd();
        let mut command = Command::new(exe);
        command
            .arg("daemon")
            .env(LOCK_FD, fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The child inherits this locked open-file description across exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(runtime_fault)?;
        drop(lock);
        loop {
            if let Some(socket) = self.connect_existing()? {
                return Ok(socket);
            }
            if child.try_wait().map_err(runtime_fault)?.is_some() {
                return Err(Fault::new(
                    Kind::Runtime,
                    "The daemon exited before it owned the listener.",
                ));
            }
            if Instant::now() >= deadline {
                return Err(locked());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn open_lock(&self) -> Result<File> {
        open_private_lock(&self.home.join("daemon.lock"))
    }

    fn listen(&self) -> Result<UnixListener> {
        match fs::symlink_metadata(&self.socket) {
            Ok(stat) => {
                if !stat.file_type().is_socket() || stat.uid() != euid() {
                    return Err(Fault::new(
                        Kind::PermissionDenied,
                        "The runtime socket path is occupied by a different file.",
                    ));
                }
                if self.connect_existing()?.is_some() {
                    return Err(Fault::new(
                        Kind::Conflict,
                        "The runtime socket is already listening.",
                    ));
                }
                fs::remove_file(&self.socket).map_err(runtime_fault)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(runtime_fault(error)),
        }
        UnixListener::bind(&self.socket).map_err(runtime_fault)
    }
}

fn open_private_lock(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(runtime_fault)?;
    let attributes = lock.metadata().map_err(runtime_fault)?;
    if !attributes.is_file() || attributes.uid() != euid() || attributes.mode() & 0o077 != 0 {
        return Err(Fault::new(
            Kind::PermissionDenied,
            "A daemon lock must be a private regular file owned by the current user.",
        ));
    }
    Ok(lock)
}

fn locked() -> Fault {
    Fault::new(
        Kind::ResourceLocked,
        "The daemon startup lock is held. Retry after 100 ms.",
    )
}

fn try_lock(file: &File) -> Result<bool> {
    // The open file remains valid for the nonblocking flock call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(runtime_fault(error))
    }
}

fn normalized(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().zip(path.file_name()).ok_or_else(|| {
                Fault::usage("Use a state directory whose path has no unresolved dot components.")
            })?;
            Ok(normalized(parent.0)?.join(parent.1))
        }
        Err(error) => Err(runtime_fault(error)),
    }
}

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(runtime_fault)?;
    let stat = fs::symlink_metadata(path).map_err(runtime_fault)?;
    if !stat.is_dir() || stat.uid() != euid() || stat.mode() & 0o077 != 0 {
        return Err(Fault::new(
            Kind::PermissionDenied,
            "State and runtime directories must be private directories owned by the current user.",
        ));
    }
    Ok(())
}

pub(crate) fn euid() -> u32 {
    // geteuid has no pointer or lifetime requirements.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "macos")]
fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // The socket and both output pointers are live for the call.
    let result = unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) };
    if result == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // getsockopt initializes credentials on success, with exactly this capacity.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(unsafe { credentials.assume_init() }.uid)
}

pub fn runtime_fault(error: io::Error) -> Fault {
    let kind = if error.kind() == io::ErrorKind::PermissionDenied {
        Kind::PermissionDenied
    } else {
        Kind::Runtime
    };
    Fault::new(kind, format!("Local I/O failed ({:?}).", error.kind()))
}

pub fn inherited_server() -> Option<Result<u8>> {
    env::var_os(LOCK_FD).map(|raw| {
        let fd: RawFd = raw
            .to_str()
            .and_then(|raw| raw.parse().ok())
            .filter(|fd| *fd >= 3)
            .ok_or_else(|| Fault::usage("Invalid inherited daemon lock."))?;
        serve(Some(fd))
    })
}

pub fn foreground_server() -> Result<u8> {
    serve(None)
}

fn serve(inherited: Option<RawFd>) -> Result<u8> {
    let paths = Paths::load()?;
    paths.ensure_home()?;
    private_dir(paths.runtime())?;
    let expected = paths.open_lock()?;
    let lock = if let Some(fd) = inherited {
        // fcntl confirms the descriptor exists before adopting ownership.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || fd == expected.as_raw_fd()
        {
            return Err(locked());
        }
        // The descriptor was inherited from the spawning launcher.
        let file = unsafe { File::from_raw_fd(fd) };
        let actual = file.metadata().map_err(runtime_fault)?;
        let expected = expected.metadata().map_err(runtime_fault)?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            return Err(locked());
        }
        file
    } else {
        expected
    };
    if !try_lock(&lock)? {
        return Err(locked());
    }
    // Distinct stores can explicitly choose the same runtime directory.
    // Serialize path replacement and cleanup independently of the store lock.
    let socket_lock = open_private_lock(&paths.runtime().join("socket.lock"))?;
    if !try_lock(&socket_lock)? {
        return Err(locked());
    }
    let socket = paths.listen()?;
    let result = daemon::serve(socket, &paths);
    if let Err(error) = fs::remove_file(&paths.socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return result.and(Err(runtime_fault(error)));
    }
    result
}

pub struct Client {
    io: BufReader<UnixStream>,
    next: i64,
}

impl Client {
    pub fn open(
        paths: &Paths,
        role: Role,
        principal: Option<&Principal>,
        spawn: bool,
    ) -> Result<Option<Self>> {
        let socket = if spawn {
            Some(paths.connect()?)
        } else {
            paths.connect_existing()?
        };
        socket
            .map(|socket| Self::hello(socket, paths, role, principal))
            .transpose()
    }

    fn hello(
        socket: UnixStream,
        paths: &Paths,
        role: Role,
        principal: Option<&Principal>,
    ) -> Result<Self> {
        socket
            .set_read_timeout(Some(RPC_TIMEOUT))
            .map_err(runtime_fault)?;
        socket
            .set_write_timeout(Some(RPC_TIMEOUT))
            .map_err(runtime_fault)?;
        let mut client = Self {
            io: BufReader::new(socket),
            next: 1,
        };
        let mut args = json!({"generation":wire::GENERATION,"role":role,"client":"ap","store":paths.identity()});
        if let Some(principal) = principal {
            args["session"] = json!(principal.as_str());
        }
        client.call("hello", args)?;
        Ok(client)
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Id> {
        let id = Id::Number(self.next);
        self.next += 1;
        let mut frame =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        frame.push(b'\n');
        if frame.len() > wire::FRAME_BYTES {
            return Err(Fault::usage("The request exceeds the frame byte limit."));
        }
        self.io.get_mut().write_all(&frame).map_err(runtime_fault)?;
        Ok(id)
    }

    pub fn read_with_timeout(&mut self, timeout: Duration) -> Result<Option<Value>> {
        self.io
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(runtime_fault)?;
        let mut frame = Vec::new();
        match wire::read_frame(&mut self.io, &mut frame) {
            Ok(true) => Ok(Some(serde_json::from_slice(&frame)?)),
            Ok(false) => Err(Fault::new(
                Kind::Runtime,
                "The daemon closed the connection.",
            )),
            Err(error)
                if frame.is_empty()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                Ok(None)
            }
            Err(error) => Err(runtime_fault(error)),
        }
    }

    pub fn call(&mut self, method: &str, args: Value) -> Result<Value> {
        let id = self.request(method, args)?;
        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(frame) = self.read_with_timeout(remaining)? else {
                break;
            };
            if frame.get("id") != Some(&json!(id)) {
                continue;
            }
            if let Some(error) = frame.get("error") {
                return Err(wire::from_error(error));
            }
            return frame
                .get("result")
                .cloned()
                .ok_or_else(|| Fault::new(Kind::Runtime, "The daemon returned no result."));
        }
        Err(Fault::new(
            Kind::Runtime,
            "The daemon did not respond before the request deadline.",
        ))
    }

    pub fn into_stream(self) -> UnixStream {
        self.io.into_inner()
    }
}

pub fn stdio_relay(role: Role) -> Result<()> {
    let paths = Paths::load()?;
    let client = Client::open(&paths, role, None, true)?.expect("spawn returns a connection");
    let mut socket = client.into_stream();
    socket.set_read_timeout(None).map_err(runtime_fault)?;
    let mut input_socket = socket.try_clone().map_err(runtime_fault)?;
    // Process exit cancels a blocked stdin read if the daemon ends first.
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input_socket);
        let _ = input_socket.shutdown(std::net::Shutdown::Write);
    });
    let mut stdout = io::stdout().lock();
    io::copy(&mut socket, &mut stdout).map_err(runtime_fault)?;
    stdout.flush().map_err(runtime_fault)?;
    Ok(())
}
