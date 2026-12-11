//! Reuse one running viewer per Windows session.
//!
//! A named mutex decides which process owns the viewer. Later launches connect
//! to a named pipe served by the owner and ask it to focus the window or open a
//! path. The mutex and pipe are created with an owner-only DACL, so another
//! user (or a lower-integrity process) cannot squat the names, connect to the
//! pipe, or impersonate the viewer to a later launch.

use std::ffi::{OsStr, OsString};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE,
    ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_WRITE,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, SetLastError,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcessId, GetCurrentThreadId, OpenThread, THREAD_TERMINATE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;

const MUTEX_NAME: &str = r"Local\picasa-rs-single-instance";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BODY: usize = 128 * 1024;
const KIND_FOCUS: u8 = 0;
const KIND_OPEN: u8 = 1;
const HEADER_LEN: usize = 5;

#[cfg(test)]
static PIPE_TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// What a later launch asks the running viewer to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Bring the window to the foreground without changing the photo.
    Focus,
    /// Open a file or directory, replacing the current folder listing.
    Open(PathBuf),
}

/// Keeps the single-instance mutex alive for as long as the process runs.
pub struct SingleInstance {
    handle: HANDLE,
}

impl SingleInstance {
    /// Returns `Some` when this process owns the viewer and `None` when another
    /// process already does. The mutex is released by the OS on process exit,
    /// so a crashed viewer never blocks the next launch.
    pub fn acquire() -> Result<Option<Self>> {
        let name = wide(MUTEX_NAME);
        let security = owner_only_or_default();
        let attributes = security
            .as_ref()
            .map_or(std::ptr::null(), |security| &security.attributes);
        // SAFETY: `name` is a valid null-terminated UTF-16 string and the
        // security attributes (when present) outlive the call.
        unsafe { SetLastError(0) };
        let handle = unsafe { CreateMutexW(attributes, 0, name.as_ptr()) };
        if handle.is_null() {
            let error = unsafe { GetLastError() };
            if error == ERROR_ACCESS_DENIED {
                // A viewer at a different integrity level owns the name; let
                // the forwarding attempt decide what happens next.
                return Ok(None);
            }
            bail!("could not create the single-instance mutex (error {error})");
        }

        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: the handle came from CreateMutexW and is still open.
            unsafe { CloseHandle(handle) };
            return Ok(None);
        }

        Ok(Some(Self { handle }))
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this guard and is closed once.
        unsafe { CloseHandle(self.handle) };
    }
}

/// Security attributes carrying an owner-only DACL: SDDL `D:P(A;;GA;;;OW)`
/// is a protected DACL granting full control to the object owner (the
/// current user). The session-scoped names alone are only a convention —
/// with the default DACL another local user/context could pre-create the
/// pipe name, connect to the pipe, or impersonate the viewer.
struct OwnerOnlySecurity {
    attributes: SECURITY_ATTRIBUTES,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl OwnerOnlySecurity {
    fn new() -> Result<Self> {
        let sddl = wide("D:P(A;;GA;;;OW)");
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is null-terminated and `descriptor` is a valid
        // out-pointer. On success it must be freed with `LocalFree`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1, // SDDL_REVISION_1
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || descriptor.is_null() {
            bail!(
                "could not build the owner-only security descriptor: {}",
                io::Error::last_os_error()
            );
        }
        Ok(Self {
            attributes: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
            descriptor,
        })
    }
}

impl Drop for OwnerOnlySecurity {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from
        // `ConvertStringSecurityDescriptorToSecurityDescriptorW` above and
        // is freed exactly once here.
        unsafe {
            LocalFree(self.descriptor as *mut _);
        }
    }
}

/// Build the owner-only attributes, falling back to the default DACL with a
/// warning if the descriptor cannot be built: single-instance hand-off is a
/// convenience feature and must not stop the viewer from starting.
fn owner_only_or_default() -> Option<OwnerOnlySecurity> {
    match OwnerOnlySecurity::new() {
        Ok(security) => Some(security),
        Err(error) => {
            log::warn!(
                "single-instance owner-only DACL unavailable, using default DACL: {error:#}"
            );
            None
        }
    }
}

/// Start the pipe server that receives requests from later launches.
pub fn start_server(proxy: EventLoopProxy<UserEvent>) -> Result<()> {
    let name = pipe_name()?;
    thread::Builder::new()
        .name("picasa-rs-single-instance".to_string())
        .spawn(move || {
            serve(&name, |request| {
                let event = match request {
                    Request::Focus => UserEvent::Focus,
                    Request::Open(path) => UserEvent::OpenPath(path),
                };
                proxy.send_event(event).is_ok()
            });
        })
        .context("could not start the single-instance listener")?;
    Ok(())
}

/// Ask the running viewer to handle `request`.
pub fn forward(request: &Request) -> Result<()> {
    forward_to(&pipe_name()?, request)
}

fn pipe_name() -> Result<String> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid out pointer.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
        bail!(
            "could not determine the Windows session id (error {})",
            unsafe { GetLastError() }
        );
    }
    Ok(format!(r"\\.\pipe\picasa-rs-{session}"))
}

fn serve(name: &str, mut deliver: impl FnMut(Request) -> bool) {
    let name = wide(name);
    let security = owner_only_or_default();
    let attributes = security
        .as_ref()
        .map_or(std::ptr::null(), |security| &security.attributes);
    let mut create_failures = 0u32;
    loop {
        // SAFETY: the name is a valid null-terminated UTF-16 string; the
        // security attributes (when present) outlive every call below.
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                4096,
                0,
                attributes,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // A squatted name or transient failure must not kill the
            // listener permanently: retry briefly, then give up loudly.
            create_failures += 1;
            let error = unsafe { GetLastError() };
            if create_failures >= 20 {
                log::warn!("single-instance pipe could not be created (error {error}); giving up");
                return;
            }
            log::debug!("single-instance pipe create failed (error {error}), retrying");
            thread::sleep(Duration::from_millis(250));
            continue;
        }
        create_failures = 0;

        // SAFETY: `handle` is a pipe server created above.
        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        let connect_error = if connected == 0 {
            unsafe { GetLastError() }
        } else {
            0
        };
        if connected == 0 && connect_error != ERROR_PIPE_CONNECTED {
            // SAFETY: `handle` is still owned here.
            unsafe { CloseHandle(handle) };
            if connect_error == ERROR_NO_DATA {
                // ERROR_NO_DATA: the client went away between create and
                // connect. Recreate the pipe and keep waiting.
                continue;
            }
            log::warn!("single-instance pipe connect failed (error {connect_error})");
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        let request = read_request_with_timeout(handle);
        // SAFETY: `handle` is a connected pipe server owned here.
        unsafe {
            DisconnectNamedPipe(handle);
            CloseHandle(handle);
        }

        match request {
            Ok(Some(request)) => {
                if !deliver(request) {
                    return;
                }
            }
            Ok(None) => {}
            Err(error) => log::debug!("single-instance request was ignored: {error}"),
        }
    }
}

fn forward_to(name: &str, request: &Request) -> Result<()> {
    let frame = encode(request)?;
    let name = wide(name);
    let deadline = Instant::now() + CONNECT_TIMEOUT;

    // The new process was just launched by the user and may bring the running
    // viewer to the foreground; without this Windows only flashes its taskbar
    // button. ASFW_ANY is u32::MAX.
    // SAFETY: plain Win32 call with no pointers.
    unsafe { AllowSetForegroundWindow(u32::MAX) };

    loop {
        // SAFETY: the name is a valid null-terminated UTF-16 string and the
        // optional arguments are null.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let result = write_with_deadline(handle, &frame, CONNECT_TIMEOUT);
            // SAFETY: `handle` came from CreateFileW and is closed once,
            // after the writer thread finished or was cancelled and joined.
            unsafe { CloseHandle(handle) };
            return result.context("could not send the request to the running viewer");
        }

        let error = unsafe { GetLastError() };
        if !is_retryable(error) || Instant::now() >= deadline {
            bail!("could not connect to the running viewer (error {error})");
        }
        if error == ERROR_PIPE_BUSY {
            // SAFETY: the name is valid and the timeout is bounded.
            unsafe { WaitNamedPipeW(name.as_ptr(), 250) };
        } else {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn is_retryable(error: u32) -> bool {
    error == ERROR_FILE_NOT_FOUND || error == ERROR_PIPE_BUSY
}

/// Read a request, cancelling the read if the client connects and stalls so
/// the listener cannot be blocked forever by one held-open connection.
fn read_request_with_timeout(handle: HANDLE) -> io::Result<Option<Request>> {
    let (done, waiting) = std::sync::mpsc::channel::<()>();
    // This thread is the one blocked in `ReadFile` below (the serve loop).
    // SAFETY: plain call with no pointers.
    let reader_id = unsafe { GetCurrentThreadId() };
    let watchdog = thread::spawn(move || {
        if waiting
            .recv_timeout(READ_TIMEOUT)
            .is_err_and(|error| error == std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            cancel_thread_io(reader_id);
        }
    });
    let request = read_request(handle);
    drop(done);
    let _ = watchdog.join();
    request
}

/// Cancel synchronous I/O issued by the given thread. `CancelIoEx` with a
/// null overlapped pointer only cancels the *calling* thread's I/O, so a
/// watchdog must use `CancelSynchronousIo` aimed at the blocked thread.
fn cancel_thread_io(thread_id: u32) {
    // SAFETY: opens the thread by id solely to cancel its synchronous I/O;
    // the handle is closed immediately after use.
    let thread = unsafe { OpenThread(THREAD_TERMINATE, 0, thread_id) };
    if thread.is_null() {
        log::debug!(
            "could not open thread {thread_id} to cancel its pipe I/O (error {})",
            unsafe { GetLastError() }
        );
        return;
    }
    // SAFETY: `thread` is a valid thread handle owned here.
    unsafe {
        CancelSynchronousIo(thread);
        CloseHandle(thread);
    }
}

enum WriteMessage {
    ThreadId(u32),
    Done(io::Result<()>),
}

/// Write `frame` (and flush) on a helper thread with a deadline, so a pipe
/// owner that never reads cannot block this launch forever. The helper is
/// cancelled and joined before returning on timeout, so the caller may
/// close `handle` right away.
fn write_with_deadline(handle: HANDLE, frame: &[u8], timeout: Duration) -> io::Result<()> {
    let raw = handle as usize;
    let buffer = frame.to_vec();
    let (sender, receiver) = std::sync::mpsc::channel::<WriteMessage>();
    let writer = thread::spawn(move || {
        // SAFETY: plain call with no pointers; identifies this thread so
        // the caller can cancel a stalled synchronous write.
        let _ = sender.send(WriteMessage::ThreadId(unsafe { GetCurrentThreadId() }));
        let mut result = write_all(raw as HANDLE, &buffer);
        if result.is_ok() {
            // SAFETY: the handle stays open until the caller has joined
            // this thread; it is only used for this flush.
            if unsafe { FlushFileBuffers(raw as HANDLE) } == 0 {
                result = Err(io::Error::last_os_error());
            }
        }
        let _ = sender.send(WriteMessage::Done(result));
    });

    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out sending the request to the running viewer",
        )
    };
    // The writer reports its thread id before touching the pipe; that
    // message is queued immediately, so this wait is effectively instant.
    let thread_id = match receiver.recv_timeout(timeout) {
        Ok(WriteMessage::ThreadId(id)) => id,
        _ => {
            let _ = writer.join();
            return Err(timed_out());
        }
    };
    match receiver.recv_timeout(timeout) {
        Ok(WriteMessage::Done(result)) => {
            let _ = writer.join();
            result
        }
        _ => {
            cancel_thread_io(thread_id);
            let _ = writer.join();
            Err(timed_out())
        }
    }
}

fn read_request(handle: HANDLE) -> io::Result<Option<Request>> {
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        let mut read = 0u32;
        // SAFETY: the buffer is valid for the requested length.
        let ok = unsafe {
            ReadFile(
                handle,
                header[filled..].as_mut_ptr(),
                (HEADER_LEN - filled) as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if filled == 0 && error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                return Ok(None);
            }
            return Err(error);
        }
        if read == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the request header was truncated",
            ));
        }
        filled += read as usize;
    }

    let (kind, length) = parse_header(&header).map_err(invalid_data)?;
    let mut body = vec![0u8; length];
    read_exact(handle, &mut body)?;
    decode_body(kind, &body).map(Some).map_err(invalid_data)
}

fn read_exact(handle: HANDLE, buffer: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        let mut read = 0u32;
        // SAFETY: the buffer is valid for the requested length.
        let ok = unsafe {
            ReadFile(
                handle,
                buffer[filled..].as_mut_ptr(),
                (buffer.len() - filled) as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the request body was truncated",
            ));
        }
        filled += read as usize;
    }
    Ok(())
}

fn write_all(handle: HANDLE, buffer: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while written < buffer.len() {
        let mut count = 0u32;
        // SAFETY: the buffer is valid for the requested length.
        let ok = unsafe {
            WriteFile(
                handle,
                buffer[written..].as_ptr(),
                (buffer.len() - written) as u32,
                &mut count,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the pipe accepted no bytes",
            ));
        }
        written += count as usize;
    }
    Ok(())
}

fn encode(request: &Request) -> Result<Vec<u8>> {
    let (kind, path) = match request {
        Request::Focus => (KIND_FOCUS, None),
        Request::Open(path) => (KIND_OPEN, Some(path)),
    };
    let body = match path {
        Some(path) => path_bytes(path)?,
        None => Vec::new(),
    };
    let length = u32::try_from(body.len()).context("the request path is too long")?;
    let mut frame = Vec::with_capacity(HEADER_LEN + body.len());
    frame.push(kind);
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

fn path_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    if bytes.len() > MAX_BODY {
        bail!("the path is too long to forward");
    }
    Ok(bytes)
}

fn parse_header(header: &[u8; HEADER_LEN]) -> Result<(u8, usize)> {
    let length = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if length > MAX_BODY {
        bail!("the request is too large");
    }
    if header[0] != KIND_FOCUS && header[0] != KIND_OPEN {
        bail!("unknown request kind {}", header[0]);
    }
    if header[0] == KIND_FOCUS && length != 0 {
        bail!("a focus request cannot carry a path");
    }
    Ok((header[0], length))
}

fn decode_body(kind: u8, body: &[u8]) -> Result<Request> {
    match kind {
        KIND_FOCUS => Ok(Request::Focus),
        KIND_OPEN => {
            if body.is_empty() || !body.len().is_multiple_of(2) {
                bail!("the request path is malformed");
            }
            let units: Vec<u16> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            if units.contains(&0) {
                bail!("the request path contains an interior NUL");
            }
            Ok(Request::Open(PathBuf::from(OsString::from_wide(&units))))
        }
        other => bail!("unknown request kind {other}"),
    }
}

fn invalid_data(error: anyhow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        HEADER_LEN, KIND_FOCUS, KIND_OPEN, MAX_BODY, OwnerOnlySecurity, PIPE_TEST_COUNTER, Request,
        decode_body, encode, forward_to, is_retryable, parse_header, serve,
    };
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
    };

    #[test]
    fn focus_requests_round_trip() {
        let frame = encode(&Request::Focus).unwrap();
        assert_eq!(frame.len(), HEADER_LEN);
        let header: [u8; HEADER_LEN] = frame[..HEADER_LEN].try_into().unwrap();
        let (kind, length) = parse_header(&header).unwrap();
        assert_eq!(kind, KIND_FOCUS);
        assert_eq!(length, 0);
        assert_eq!(
            decode_body(kind, &frame[HEADER_LEN..]).unwrap(),
            Request::Focus
        );
    }

    #[test]
    fn unicode_paths_round_trip() {
        let path = PathBuf::from(r"C:\Фотографии\naïve 写真.jpg");
        let frame = encode(&Request::Open(path.clone())).unwrap();
        let header: [u8; HEADER_LEN] = frame[..HEADER_LEN].try_into().unwrap();
        let (kind, length) = parse_header(&header).unwrap();
        assert_eq!(kind, KIND_OPEN);
        assert_eq!(length, frame.len() - HEADER_LEN);
        assert_eq!(
            decode_body(kind, &frame[HEADER_LEN..]).unwrap(),
            Request::Open(path)
        );
    }

    #[test]
    fn malformed_headers_are_rejected() {
        assert!(parse_header(&[9, 0, 0, 0, 0]).is_err());
        assert!(parse_header(&[KIND_FOCUS, 1, 0, 0, 0]).is_err());
        let oversized = (MAX_BODY as u32 + 1).to_le_bytes();
        let mut header = [0u8; HEADER_LEN];
        header[0] = KIND_OPEN;
        header[1..].copy_from_slice(&oversized);
        assert!(parse_header(&header).is_err());
        assert!(decode_body(KIND_OPEN, &[0x41]).is_err());
        assert!(decode_body(KIND_OPEN, &[]).is_err());
        // Interior NUL (units [0, 65]) must not smuggle a truncated path
        // into later C-string shell APIs.
        assert!(decode_body(KIND_OPEN, &[0, 0, 65, 0]).is_err());
    }

    #[test]
    fn owner_only_security_descriptor_is_created() {
        let security = OwnerOnlySecurity::new().unwrap();
        assert!(!security.descriptor.is_null());
    }

    #[test]
    fn only_missing_or_busy_pipes_are_retried() {
        assert!(is_retryable(ERROR_FILE_NOT_FOUND));
        assert!(is_retryable(ERROR_PIPE_BUSY));
        assert!(!is_retryable(ERROR_ACCESS_DENIED));
    }

    #[test]
    fn a_running_server_receives_forwarded_requests() {
        let counter = PIPE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"\\.\pipe\picasa-rs-test-{}-{counter}", std::process::id());
        let server_name = name.clone();
        let (sender, receiver) = mpsc::channel();
        let server = thread::spawn(move || {
            serve(&server_name, |request| {
                sender.send(request).unwrap();
                false
            });
        });

        let path = PathBuf::from(r"C:\Photos\naïve 写真.jpg");
        forward_to(&name, &Request::Open(path.clone())).unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            Request::Open(path)
        );
        server.join().unwrap();
    }

    #[test]
    fn stalled_client_does_not_block_the_next_request() {
        use std::os::windows::ffi::OsStrExt;

        use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};

        let counter = PIPE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            r"\\.\pipe\picasa-rs-teststall-{}-{counter}",
            std::process::id()
        );
        let server_name = name.clone();
        let (sender, receiver) = mpsc::channel();
        let server = thread::spawn(move || {
            serve(&server_name, |request| {
                sender.send(request).unwrap();
                false
            });
        });
        thread::sleep(Duration::from_millis(300));

        // Squatter: connect and send nothing. The server's read watchdog
        // must cancel this connection and still serve the next client.
        let wide_name: Vec<u16> = std::ffi::OsStr::new(&name)
            .encode_wide()
            .chain(Some(0))
            .collect();
        let squatter = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(squatter, INVALID_HANDLE_VALUE);

        forward_to(&name, &Request::Focus).unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(8)).unwrap(),
            Request::Focus
        );
        // SAFETY: `squatter` came from CreateFileW above and is closed once.
        unsafe { CloseHandle(squatter) };
        server.join().unwrap();
    }
}
