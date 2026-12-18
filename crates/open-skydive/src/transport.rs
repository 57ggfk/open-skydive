//! Windows named-pipe transport shared by the daemon and the thin MCP shim.
//!
//! Wire format: at most one newline-terminated JSON message per direction, per connection.
//! - forward writes one request line and reads at most one response line.
//! - serve reads one request line, runs the handler and writes one response line when the
//!   handler returns Some. When the handler returns None (a JSON-RPC notification) nothing is
//!   written and the connection is closed; the client observes that as Ok(None).
//!
//! Limits: requests are bounded by MAX_REQUEST_BYTES (1 MiB) and responses by
//! MAX_RESPONSE_BYTES (16 MiB). Every pipe operation is overlapped with a bounded wait, so a
//! client that connects and then stalls cannot pin the daemon.
//!
//! Security: the pipe is created with PIPE_REJECT_REMOTE_CLIENTS and an explicit DACL granting
//! only the current user's SID and LocalSystem - never the default EVERYONE/NULL DACL. The
//! daemon creates the first instance with FILE_FLAG_FIRST_PIPE_INSTANCE, so a process that
//! squats on the fixed pipe name before the daemon starts makes serve fail instead of silently
//! taking the name over. The client opens the pipe with SECURITY_IDENTIFICATION, so the server
//! may learn who the client is but cannot impersonate it.
//!
//! Known limitation (server authentication): the client checks that the process owning the pipe
//! runs as the same user, or as LocalSystem, whenever that process can be opened and queried. If
//! the query is refused the check is skipped and the pipe DACL plus FILE_FLAG_FIRST_PIPE_INSTANCE
//! remain the only guarantees. A same-user process that creates the pipe before the daemon, or a
//! malicious daemon already running as the same user, is not detectable here; the pipe name is
//! fixed, so there is no nonce to bind a session to.
//!
//! Nothing in this module logs or prints request or response payloads.

use serde_json::Value;
use std::sync::Arc;

/// Fixed local pipe name. No URL, model, provider or credential is encoded in it.
pub const PIPE_NAME: &str = r"\\.\pipe\open-skydive-v1";
/// Maximum encoded JSON payload of a request, excluding the newline terminator.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Maximum encoded JSON payload of a response, excluding the newline terminator.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Handler contract: one decoded JSON-RPC message in, at most one response out.
pub type Handler = Arc<dyn Fn(Value) -> Option<Value> + Send + Sync>;

// Shared deadlines keep the daemon and its MCP shim in one wait envelope. The daemon must
// outlast the slowest local capture and injection, and the client must outlast the daemon so
// a late reply can still be delivered instead of being cut off by the transport.
#[cfg(any(windows, test))]
pub(crate) const DAEMON_REPLY_BUDGET: std::time::Duration = std::time::Duration::from_secs(35);
#[cfg(any(windows, test))]
pub(crate) const RESPONSE_READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

/// Serve the daemon pipe until an unrecoverable error occurs. Never returns Ok.
#[cfg(windows)]
pub fn serve(
    handler: std::sync::Arc<dyn Fn(serde_json::Value) -> Option<serde_json::Value> + Send + Sync>,
) -> std::io::Result<()> {
    win::serve(handler)
}

/// Send one request over a fresh connection and read the single response, if any.
#[cfg(windows)]
pub fn forward(request: &serde_json::Value) -> std::io::Result<Option<serde_json::Value>> {
    win::forward(request)
}

#[cfg(not(windows))]
pub fn serve(
    _handler: std::sync::Arc<dyn Fn(serde_json::Value) -> Option<serde_json::Value> + Send + Sync>,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "named-pipe transport is available on Windows only",
    ))
}

#[cfg(not(windows))]
pub fn forward(_request: &serde_json::Value) -> std::io::Result<Option<serde_json::Value>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "named-pipe transport is available on Windows only",
    ))
}

/// Newline framing and size limits, free of any Windows API so it can be unit tested anywhere.
#[cfg(any(windows, test))]
mod framing {
    use std::io;

    fn over_limit(max: usize) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message exceeds the {max} byte transport limit"),
        )
    }

    /// Accumulates bytes until a complete newline-terminated, non-blank line is available.
    pub struct LineReader {
        buf: Vec<u8>,
        max: usize,
    }

    impl LineReader {
        pub fn new(max: usize) -> Self {
            Self {
                buf: Vec::new(),
                max,
            }
        }

        /// Bytes buffered for a line that is not complete yet.
        pub fn buffered(&self) -> usize {
            self.buf.len()
        }

        /// Feed received bytes. Returns the next complete non-blank line without its terminator,
        /// None while more bytes are needed, and an error once the limit would be exceeded.
        pub fn push(&mut self, chunk: &[u8]) -> io::Result<Option<Vec<u8>>> {
            for &byte in chunk {
                if byte == b'\n' {
                    let mut line = std::mem::take(&mut self.buf);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if line.iter().all(|b| b.is_ascii_whitespace()) {
                        continue;
                    }
                    return Ok(Some(line));
                }
                if self.buf.len() >= self.max {
                    return Err(over_limit(self.max));
                }
                self.buf.push(byte);
            }
            Ok(None)
        }
    }

    /// Framed read loop shared by the native adapter and deterministic tests.
    /// Only the I/O operation and the monotonic clock come from the caller.
    pub(super) fn read_line_with(
        reader: &mut LineReader,
        budget: std::time::Duration,
        per_op_ms: u32,
        mut read_some: impl FnMut(&mut [u8], u32) -> io::Result<usize>,
        mut now: impl FnMut() -> std::time::Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        let deadline = now() + budget;
        let mut chunk = vec![0u8; 8 * 1024];
        loop {
            let current = now();
            if current >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "message read budget exhausted",
                ));
            }
            // Round a positive sub-millisecond remainder up so a read never spins with a zero wait.
            let remaining = (deadline - current).as_millis().clamp(1, u32::MAX as u128) as u32;
            let read = match read_some(&mut chunk, remaining.min(per_op_ms.max(1))) {
                Ok(read) => read,
                // One overlapped read may expire while the handler is still working. Keep the
                // partial line and the original overall deadline, then read again.
                Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
                Err(error) => return Err(error),
            };
            if read == 0 {
                return if reader.buffered() == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed mid-message",
                    ))
                };
            }
            if let Some(line) = reader.push(&chunk[..read])? {
                return Ok(Some(line));
            }
        }
    }

    /// Encode one message as a single newline-terminated line, refusing oversized payloads.
    pub fn encode_line(value: &serde_json::Value, max: usize) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(value).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("message is not encodable as JSON: {error}"),
            )
        })?;
        if line.len() > max {
            return Err(over_limit(max));
        }
        if line.contains(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded message contains a newline and cannot be framed",
            ));
        }
        line.push(b'\n');
        Ok(line)
    }
}

#[cfg(windows)]
mod win {
    use super::framing::{LineReader, encode_line};
    use super::{Handler, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PIPE_NAME};
    use serde_json::Value;
    use std::ffi::c_void;
    use std::io;
    use std::ptr;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE,
        TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, AllocateAndInitializeSid,
        EqualSid, FreeSid, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SECURITY_NT_AUTHORITY, SetSecurityDescriptorDacl, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
        NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        WaitNamedPipeW,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
    };
    use windows::core::PCWSTR;

    /// SECURITY_DESCRIPTOR_REVISION, declared locally to avoid the Win32_System_SystemServices
    /// feature that this crate does not enable.
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    /// SECURITY_LOCAL_SYSTEM_RID, declared locally for the same reason.
    const SECURITY_LOCAL_SYSTEM_RID: u32 = 18;

    const PIPE_BUFFER: u32 = 64 * 1024;
    const READ_CHUNK: usize = 8 * 1024;
    const WRITE_CHUNK: usize = 64 * 1024;
    /// Per-operation wait for an overlapped read or write.
    const IO_TIMEOUT_MS: u32 = 5_000;
    /// Total budget for reading one message, so a slow drip cannot hold a connection open.
    const READ_BUDGET: Duration = super::RESPONSE_READ_BUDGET;
    /// How long the server waits for the client to close after consuming a response.
    const DRAIN_BUDGET: Duration = Duration::from_secs(5);
    /// Slice used while waiting for a client to connect.
    const CONNECT_POLL_MS: u32 = 1_000;
    /// How long the client waits for a free pipe instance.
    const CONNECT_WAIT_MS: u32 = 5_000;
    const CONNECT_ATTEMPTS: u32 = 3;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this wrapper and closed exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Win32 code carried by a windows::core::Error, or 0 when it is not a Win32 failure.
    fn win32_code(error: &windows::core::Error) -> u32 {
        let hresult = error.code().0 as u32;
        if hresult & 0xFFFF_0000 == 0x8007_0000 {
            hresult & 0x0000_FFFF
        } else {
            0
        }
    }

    /// Errors carry OS codes only; no payload text is ever attached to them.
    fn api_error(error: &windows::core::Error) -> io::Error {
        match win32_code(error) {
            0 => io::Error::other(format!("windows api error 0x{:08x}", error.code().0 as u32)),
            code => io::Error::from_raw_os_error(code as i32),
        }
    }

    fn is_closed(code: u32) -> bool {
        code == ERROR_BROKEN_PIPE.0 || code == ERROR_NO_DATA.0 || code == ERROR_PIPE_NOT_CONNECTED.0
    }

    fn is_transient(code: u32) -> bool {
        code == ERROR_NO_DATA.0 || code == ERROR_PIPE_NOT_CONNECTED.0 || code == ERROR_BROKEN_PIPE.0
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn event() -> io::Result<OwnedHandle> {
        // SAFETY: no security attributes and a null name are valid for a private event object.
        let handle = unsafe { CreateEventW(None, TRUE, FALSE, PCWSTR::null()) }
            .map_err(|e| api_error(&e))?;
        Ok(OwnedHandle(handle))
    }

    enum Completion {
        Done(u32),
        TimedOut,
    }

    /// Wait for a pending overlapped operation, cancelling it when the bounded wait expires.
    fn finish(
        pipe: HANDLE,
        event: HANDLE,
        overlapped: &OVERLAPPED,
        timeout_ms: u32,
    ) -> io::Result<Completion> {
        // SAFETY: event belongs to overlapped, which is still alive for this call.
        match unsafe { WaitForSingleObject(event, timeout_ms) } {
            WAIT_OBJECT_0 => {
                let mut transferred = 0u32;
                // SAFETY: the operation completed on the handle we started it on.
                unsafe {
                    GetOverlappedResult(
                        pipe,
                        overlapped as *const OVERLAPPED,
                        &mut transferred,
                        FALSE,
                    )
                }
                .map_err(|e| api_error(&e))?;
                Ok(Completion::Done(transferred))
            }
            WAIT_TIMEOUT => {
                // SAFETY: cancels only this operation; the result is reaped before reuse.
                unsafe { CancelIoEx(pipe, Some(overlapped as *const OVERLAPPED)) }
                    .map_err(|e| api_error(&e))?;
                let mut transferred = 0u32;
                // SAFETY: reaps the cancelled operation so the handle can be reused.
                let _ = unsafe {
                    GetOverlappedResult(
                        pipe,
                        overlapped as *const OVERLAPPED,
                        &mut transferred,
                        TRUE,
                    )
                };
                Ok(Completion::TimedOut)
            }
            other => Err(io::Error::other(format!(
                "overlapped wait failed: {}",
                other.0
            ))),
        }
    }

    /// One bounded overlapped read. A closed peer is reported as Ok(0).
    fn read_some(pipe: HANDLE, buffer: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        let event = event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        let mut read = 0u32;
        // SAFETY: buffer outlives the operation because the result is reaped before returning.
        match unsafe {
            ReadFile(
                pipe,
                Some(&mut *buffer),
                Some(&mut read),
                Some(&mut overlapped as *mut OVERLAPPED),
            )
        } {
            Ok(()) => Ok(read as usize),
            Err(error) => {
                let code = win32_code(&error);
                if is_closed(code) {
                    return Ok(0);
                }
                if code != ERROR_IO_PENDING.0 {
                    return Err(api_error(&error));
                }
                match finish(pipe, event.0, &overlapped, timeout_ms)? {
                    Completion::Done(bytes) => Ok(bytes as usize),
                    Completion::TimedOut => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "pipe read timed out",
                    )),
                }
            }
        }
    }

    fn write_all(pipe: HANDLE, data: &[u8], timeout_ms: u32) -> io::Result<()> {
        for chunk in data.chunks(WRITE_CHUNK) {
            // A fresh manual-reset event per operation: a reused one stays signalled.
            let event = event()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            };
            let mut written = 0u32;
            // SAFETY: chunk outlives the operation because the result is reaped before the next
            // slice is taken.
            let transferred = match unsafe {
                WriteFile(
                    pipe,
                    Some(chunk),
                    Some(&mut written),
                    Some(&mut overlapped as *mut OVERLAPPED),
                )
            } {
                Ok(()) => written,
                Err(error) => {
                    if win32_code(&error) != ERROR_IO_PENDING.0 {
                        return Err(api_error(&error));
                    }
                    match finish(pipe, event.0, &overlapped, timeout_ms)? {
                        Completion::Done(bytes) => bytes,
                        Completion::TimedOut => {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "pipe write timed out",
                            ));
                        }
                    }
                }
            };
            if transferred == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pipe write transferred no bytes",
                ));
            }
            if (transferred as usize) != chunk.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pipe write was short",
                ));
            }
        }
        Ok(())
    }

    /// Read one framed line; a clean close with no bytes signals a notification.
    fn read_line(
        pipe: HANDLE,
        reader: &mut LineReader,
        budget: Duration,
        per_op_ms: u32,
    ) -> io::Result<Option<Vec<u8>>> {
        super::framing::read_line_with(
            reader,
            budget,
            per_op_ms,
            |buffer, timeout| read_some(pipe, buffer, timeout),
            Instant::now,
        )
    }

    /// Wait, bounded, until the peer closes after consuming the response. Disconnecting earlier
    /// would discard data still queued in the pipe.
    fn await_close(pipe: HANDLE, budget: Duration) {
        let deadline = Instant::now() + budget;
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let remaining = (deadline - now).as_millis().min(u32::MAX as u128) as u32;
            match read_some(pipe, &mut chunk, remaining.min(IO_TIMEOUT_MS)) {
                Ok(0) => return,
                Ok(_) => continue,
                Err(_) => return,
            }
        }
    }

    struct TokenUserBuf {
        words: Vec<u64>,
    }

    impl TokenUserBuf {
        fn read(token: HANDLE) -> io::Result<Self> {
            let mut needed = 0u32;
            // SAFETY: a null buffer with length 0 only asks for the required size.
            let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
            if needed == 0 {
                return Err(io::Error::other("token user size is unavailable"));
            }
            // 8-byte words keep the TOKEN_USER pointer field aligned.
            let mut words = vec![0u64; (needed as usize).div_ceil(8)];
            // SAFETY: the buffer is at least needed bytes long and correctly aligned.
            unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(words.as_mut_ptr() as *mut c_void),
                    (words.len() * 8) as u32,
                    &mut needed,
                )
            }
            .map_err(|e| api_error(&e))?;
            Ok(Self { words })
        }

        fn sid(&self) -> PSID {
            // SAFETY: the buffer holds a TOKEN_USER filled by GetTokenInformation and stays
            // alive as long as self.
            unsafe { (*(self.words.as_ptr() as *const TOKEN_USER)).User.Sid }
        }
    }

    fn current_user_token() -> io::Result<OwnedHandle> {
        let mut token = HANDLE(ptr::null_mut());
        // SAFETY: the pseudo handle from GetCurrentProcess is always valid.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|e| api_error(&e))?;
        Ok(OwnedHandle(token))
    }

    fn local_system_sid() -> io::Result<PSID> {
        let mut sid = PSID(ptr::null_mut());
        // SAFETY: one sub-authority with the well-known LocalSystem RID; freed by the caller.
        unsafe {
            AllocateAndInitializeSid(
                &SECURITY_NT_AUTHORITY,
                1,
                SECURITY_LOCAL_SYSTEM_RID,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut sid,
            )
        }
        .map_err(|e| api_error(&e))?;
        Ok(sid)
    }

    /// Build an ACL that grants read/write to exactly the given SIDs.
    fn build_acl(sids: &[PSID]) -> io::Result<Vec<u32>> {
        let ace_overhead =
            (std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>()) as u32;
        let mut length = std::mem::size_of::<ACL>() as u32;
        for sid in sids {
            // SAFETY: every SID came from the token query or AllocateAndInitializeSid.
            length += ace_overhead + unsafe { GetLengthSid(*sid) };
        }
        // u32 words keep the ACL DWORD aligned.
        let mut words = vec![0u32; (length as usize).div_ceil(4)];
        let acl = words.as_mut_ptr() as *mut ACL;
        let capacity = (words.len() * 4) as u32;
        // SAFETY: words holds capacity bytes, which covers the header plus every ACE.
        unsafe { InitializeAcl(acl, capacity, ACL_REVISION) }.map_err(|e| api_error(&e))?;
        for sid in sids {
            // SAFETY: the ACL has room for this ACE and the SID outlives the call.
            unsafe {
                AddAccessAllowedAce(acl, ACL_REVISION, GENERIC_READ.0 | GENERIC_WRITE.0, *sid)
            }
            .map_err(|e| api_error(&e))?;
        }
        Ok(words)
    }

    /// Security descriptor plus the buffers it points at. The ACL lives on the heap and the
    /// descriptor in a Box, so neither moves when this struct does.
    struct PipeSecurity {
        _descriptor: Box<SECURITY_DESCRIPTOR>,
        attributes: SECURITY_ATTRIBUTES,
        _acl: Vec<u32>,
        _user: TokenUserBuf,
        system_sid: PSID,
    }

    impl PipeSecurity {
        fn new() -> io::Result<Self> {
            let token = current_user_token()?;
            let user = TokenUserBuf::read(token.0)?;
            let system_sid = local_system_sid()?;
            let acl = build_acl(&[user.sid(), system_sid])?;
            let mut descriptor = Box::new(SECURITY_DESCRIPTOR::default());
            let descriptor_ptr =
                PSECURITY_DESCRIPTOR(&mut *descriptor as *mut SECURITY_DESCRIPTOR as *mut c_void);
            // SAFETY: descriptor is a boxed, correctly sized descriptor owned by this value.
            unsafe { InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION) }
                .map_err(|e| api_error(&e))?;
            // SAFETY: the DACL is present and points at the heap ACL kept alive by _acl.
            unsafe {
                SetSecurityDescriptorDacl(
                    descriptor_ptr,
                    TRUE,
                    Some(acl.as_ptr() as *const ACL),
                    FALSE,
                )
            }
            .map_err(|e| api_error(&e))?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: &*descriptor as *const SECURITY_DESCRIPTOR as *mut c_void,
                bInheritHandle: FALSE,
            };
            Ok(Self {
                _descriptor: descriptor,
                attributes,
                _acl: acl,
                _user: user,
                system_sid,
            })
        }
    }

    impl Drop for PipeSecurity {
        fn drop(&mut self) {
            // SAFETY: only the AllocateAndInitializeSid SID is freed; the token SID lives in
            // _user and must not be passed to FreeSid.
            unsafe {
                FreeSid(self.system_sid);
            }
        }
    }

    fn create_pipe(security: &PipeSecurity, first_instance: bool) -> io::Result<HANDLE> {
        let name = wide(PIPE_NAME);
        let mut open_mode = PIPE_ACCESS_DUPLEX.0 | FILE_FLAG_OVERLAPPED.0;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE.0;
        }
        let pipe_mode = NAMED_PIPE_MODE(
            PIPE_TYPE_BYTE.0 | PIPE_READMODE_BYTE.0 | PIPE_WAIT.0 | PIPE_REJECT_REMOTE_CLIENTS.0,
        );
        // SAFETY: the name is NUL terminated and attributes outlives the call.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(open_mode),
                pipe_mode,
                1,
                PIPE_BUFFER,
                PIPE_BUFFER,
                0,
                Some(&security.attributes),
            )
        };
        if handle.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(handle)
    }

    fn connect(pipe: HANDLE) -> io::Result<()> {
        let event = event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        // SAFETY: overlapped and its event outlive the operation.
        match unsafe { ConnectNamedPipe(pipe, Some(&mut overlapped as *mut OVERLAPPED)) } {
            Ok(()) => Ok(()),
            Err(error) => {
                let code = win32_code(&error);
                if code == ERROR_PIPE_CONNECTED.0 {
                    return Ok(());
                }
                if code != ERROR_IO_PENDING.0 {
                    return Err(api_error(&error));
                }
                // A daemon waits for a client indefinitely, but never in one unbounded wait.
                loop {
                    // SAFETY: the event belongs to the pending connect.
                    match unsafe { WaitForSingleObject(event.0, CONNECT_POLL_MS) } {
                        WAIT_OBJECT_0 => {
                            let mut transferred = 0u32;
                            // SAFETY: reaps the completed connect on the same handle.
                            unsafe {
                                GetOverlappedResult(
                                    pipe,
                                    &overlapped as *const OVERLAPPED,
                                    &mut transferred,
                                    FALSE,
                                )
                            }
                            .map_err(|e| api_error(&e))?;
                            return Ok(());
                        }
                        WAIT_TIMEOUT => continue,
                        other => {
                            return Err(io::Error::other(format!(
                                "connect wait failed: {}",
                                other.0
                            )));
                        }
                    }
                }
            }
        }
    }

    fn serve_connection(pipe: HANDLE, handler: &Handler) -> io::Result<()> {
        let mut reader = LineReader::new(MAX_REQUEST_BYTES);
        let Some(line) = read_line(pipe, &mut reader, READ_BUDGET, IO_TIMEOUT_MS)? else {
            return Ok(());
        };
        let request: Value = serde_json::from_slice(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "request is not valid JSON"))?;
        let Some(response) = handler(request) else {
            // Notification: no response, and closing the connection is the signal.
            return Ok(());
        };
        let encoded = encode_line(&response, MAX_RESPONSE_BYTES)?;
        write_all(pipe, &encoded, IO_TIMEOUT_MS)?;
        await_close(pipe, DRAIN_BUDGET);
        Ok(())
    }

    pub fn serve(handler: Handler) -> io::Result<()> {
        let security = PipeSecurity::new()?;
        // Only the first instance claims the name; a squatter makes this fail.
        let pipe = OwnedHandle(create_pipe(&security, true)?);
        loop {
            if let Err(error) = connect(pipe.0) {
                let code = error.raw_os_error().map(|code| code as u32).unwrap_or(0);
                if is_transient(code) {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Err(error);
            }
            // One bad or stalled client must never take the daemon down.
            let _ = serve_connection(pipe.0, &handler);
            // SAFETY: disconnecting a connected instance is always valid.
            let _ = unsafe { DisconnectNamedPipe(pipe.0) };
        }
    }

    /// Refuse a pipe whose owning process positively runs as a different, non-SYSTEM user.
    fn verify_server(pipe: HANDLE) -> io::Result<()> {
        let mut pid = 0u32;
        // SAFETY: pipe is a connected pipe handle.
        unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }.map_err(|e| api_error(&e))?;
        // SAFETY: no arguments to validate.
        if pid == unsafe { GetCurrentProcessId() } {
            return Ok(());
        }
        // An unqueryable server falls back to the pipe DACL; see the module limitation note.
        let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) })
        else {
            return Ok(());
        };
        let process = OwnedHandle(process);
        let mut token = HANDLE(ptr::null_mut());
        // SAFETY: process is an open handle owned by this scope.
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.is_err() {
            return Ok(());
        }
        let token = OwnedHandle(token);
        let Ok(server) = TokenUserBuf::read(token.0) else {
            return Ok(());
        };
        let own_token = current_user_token()?;
        let own = TokenUserBuf::read(own_token.0)?;
        // SAFETY: both SIDs are valid while their buffers are alive.
        if unsafe { EqualSid(server.sid(), own.sid()) }.is_ok() {
            return Ok(());
        }
        let system = local_system_sid()?;
        // SAFETY: system was just allocated and is freed below.
        let is_system = unsafe { EqualSid(server.sid(), system) }.is_ok();
        // SAFETY: frees the SID allocated above exactly once.
        unsafe {
            FreeSid(system);
        }
        if is_system {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the process serving the pipe does not run as this user",
        ))
    }

    pub fn forward(request: &Value) -> io::Result<Option<Value>> {
        let payload = encode_line(request, MAX_REQUEST_BYTES)?;
        let name = wide(PIPE_NAME);
        let flags = FILE_FLAGS_AND_ATTRIBUTES(
            FILE_FLAG_OVERLAPPED.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
        );
        let mut handle = None;
        for _ in 0..CONNECT_ATTEMPTS {
            // SAFETY: the name is NUL terminated.
            if !unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), CONNECT_WAIT_MS) }.as_bool() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: no security attributes; identification-level SQOS blocks impersonation.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_EXISTING,
                    flags,
                    HANDLE(ptr::null_mut()),
                )
            };
            match opened {
                Ok(opened) => {
                    handle = Some(opened);
                    break;
                }
                Err(error) => {
                    if win32_code(&error) != ERROR_PIPE_BUSY.0 {
                        return Err(api_error(&error));
                    }
                }
            }
        }
        let pipe =
            OwnedHandle(handle.ok_or_else(|| {
                io::Error::new(io::ErrorKind::WouldBlock, "no free pipe instance")
            })?);
        verify_server(pipe.0)?;
        write_all(pipe.0, &payload, IO_TIMEOUT_MS)?;
        let mut reader = LineReader::new(MAX_RESPONSE_BYTES);
        let Some(line) = read_line(pipe.0, &mut reader, READ_BUDGET, IO_TIMEOUT_MS)? else {
            return Ok(None);
        };
        let response = serde_json::from_slice(&line).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "response is not valid JSON")
        })?;
        Ok(Some(response))
    }
}

#[cfg(test)]
mod tests {
    use super::framing::{LineReader, encode_line, read_line_with};
    use serde_json::json;
    use std::{io, time::Duration};

    #[test]
    fn line_reader_returns_complete_line_without_terminator() {
        let mut reader = LineReader::new(64);
        assert!(reader.push(b"{\"a\":1}").unwrap().is_none());
        let line = reader.push(b"\n").unwrap().expect("line is complete");
        assert_eq!(line, b"{\"a\":1}");
        assert_eq!(reader.buffered(), 0);
    }

    #[test]
    fn line_reader_assembles_split_chunks_and_trims_carriage_return() {
        let mut reader = LineReader::new(64);
        assert!(reader.push(b"{\"a\"").unwrap().is_none());
        assert!(reader.push(b":1}\r").unwrap().is_none());
        let line = reader.push(b"\n").unwrap().expect("line is complete");
        assert_eq!(line, b"{\"a\":1}");
    }

    #[test]
    fn line_reader_skips_blank_lines() {
        let mut reader = LineReader::new(64);
        assert!(reader.push(b"\n  \r\n").unwrap().is_none());
        let line = reader
            .push(b"{\"a\":1}\n")
            .unwrap()
            .expect("line is complete");
        assert_eq!(line, b"{\"a\":1}");
    }

    #[test]
    fn line_reader_rejects_payload_over_the_limit() {
        let mut reader = LineReader::new(8);
        let error = reader.push(b"123456789").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn line_reader_accepts_payload_exactly_at_the_limit() {
        let mut reader = LineReader::new(8);
        assert!(reader.push(b"12345678").unwrap().is_none());
        let line = reader.push(b"\n").unwrap().expect("line is complete");
        assert_eq!(line.len(), 8);
    }

    #[test]
    fn encode_line_terminates_with_exactly_one_newline() {
        let encoded = encode_line(&json!({"jsonrpc": "2.0", "id": 1}), 64).unwrap();
        assert_eq!(encoded.last(), Some(&b'\n'));
        assert_eq!(encoded.iter().filter(|byte| **byte == b'\n').count(), 1);
    }

    #[test]
    fn encode_line_rejects_payload_over_the_limit() {
        let value = json!({"padding": "x".repeat(64)});
        let error = encode_line(&value, 32).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn encoded_request_round_trips_through_the_reader() {
        let request = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"});
        let encoded = encode_line(&request, 1024).unwrap();
        let mut reader = LineReader::new(1024);
        let line = reader.push(&encoded).unwrap().expect("line is complete");
        let decoded: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(decoded, request);
    }

    // Scripted reads only: no Windows API, no daemon, no real waiting, no capture or input.
    enum ReadStep {
        Timeout,
        Chunk(&'static [u8]),
        Eof,
        Failure(io::ErrorKind),
    }

    fn scripted_read(
        steps: Vec<ReadStep>,
        budget_ms: u64,
        per_op_ms: u32,
    ) -> (io::Result<Option<Vec<u8>>>, Vec<u32>) {
        let clock = std::cell::Cell::new(std::time::Instant::now());
        let mut steps = steps.into_iter();
        let mut waits = Vec::new();
        let result = read_line_with(
            &mut LineReader::new(64),
            Duration::from_millis(budget_ms),
            per_op_ms,
            |buffer, wait| {
                assert!(wait > 0, "never issue a zero-duration spin read");
                waits.push(wait);
                clock.set(clock.get() + Duration::from_millis(u64::from(wait)));
                match steps.next().expect("no read beyond the overall deadline") {
                    ReadStep::Timeout => {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "slice elapsed"))
                    }
                    ReadStep::Chunk(bytes) => {
                        buffer[..bytes.len()].copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    ReadStep::Eof => Ok(0),
                    ReadStep::Failure(kind) => Err(io::Error::new(kind, "read failed")),
                }
            },
            || clock.get(),
        );
        (result, waits)
    }

    #[test]
    fn line_reader_retries_a_per_operation_timeout_until_a_response_arrives() {
        let (result, _) = scripted_read(
            vec![
                ReadStep::Timeout,
                ReadStep::Timeout,
                ReadStep::Chunk(b"{\"id\":1}\n"),
            ],
            45_000,
            5_000,
        );
        assert_eq!(result.unwrap().as_deref(), Some(&b"{\"id\":1}"[..]));
    }

    #[test]
    fn line_reader_keeps_partial_message_across_read_timeouts() {
        let (result, _) = scripted_read(
            vec![
                ReadStep::Chunk(b"{\"id\":"),
                ReadStep::Timeout,
                ReadStep::Chunk(b"1}\n"),
            ],
            45_000,
            5_000,
        );
        assert_eq!(result.unwrap().as_deref(), Some(&b"{\"id\":1}"[..]));
    }

    #[test]
    fn line_reader_stops_at_total_budget_and_clamps_last_slice() {
        let (result, waits) = scripted_read(
            vec![ReadStep::Timeout, ReadStep::Timeout, ReadStep::Timeout],
            12_000,
            5_000,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(waits, vec![5_000, 5_000, 2_000]);
    }

    #[test]
    fn line_reader_does_not_reset_deadline_after_partial_progress() {
        let (result, waits) = scripted_read(
            vec![
                ReadStep::Chunk(b"{"),
                ReadStep::Chunk(b"\"id\":"),
                ReadStep::Timeout,
            ],
            12_000,
            5_000,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(waits, vec![5_000, 5_000, 2_000]);
    }

    #[test]
    fn line_reader_propagates_non_timeout_errors_without_retry() {
        let (result, waits) = scripted_read(
            vec![ReadStep::Failure(io::ErrorKind::PermissionDenied)],
            45_000,
            5_000,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(waits, vec![5_000]);
    }

    #[test]
    fn line_reader_distinguishes_clean_close_from_incomplete_response() {
        let (clean, _) = scripted_read(vec![ReadStep::Eof], 45_000, 5_000);
        assert_eq!(clean.unwrap(), None);
        let (partial, _) = scripted_read(vec![ReadStep::Chunk(b"{"), ReadStep::Eof], 45_000, 5_000);
        assert_eq!(partial.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn response_arriving_after_thirty_seconds_still_reaches_client() {
        let mut steps: Vec<_> = (0..6).map(|_| ReadStep::Timeout).collect();
        steps.push(ReadStep::Chunk(b"{}\n"));
        let (result, waits) =
            scripted_read(steps, super::RESPONSE_READ_BUDGET.as_millis() as u64, 5_000);
        assert_eq!(result.unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(waits.len(), 7);
    }

    #[test]
    fn exhausted_read_budget_never_starts_another_io_operation() {
        let (result, waits) = scripted_read(Vec::new(), 0, 5_000);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(waits.is_empty());
    }

    #[test]
    fn response_read_budget_outlives_daemon_reply_budget() {
        let daemon_wait = super::DAEMON_REPLY_BUDGET;
        let response_wait = super::RESPONSE_READ_BUDGET;
        assert!(
            daemon_wait > Duration::from_secs(30),
            "the daemon must outlast the slowest local capture and injection"
        );
        assert!(
            response_wait >= daemon_wait + Duration::from_secs(5),
            "the client needs room to receive the daemon outcome"
        );
    }

    #[test]
    fn transport_limits_are_the_documented_sizes() {
        assert_eq!(super::MAX_REQUEST_BYTES, 1024 * 1024);
        assert_eq!(super::MAX_RESPONSE_BYTES, 16 * 1024 * 1024);
    }
}
