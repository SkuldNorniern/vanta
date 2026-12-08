//! Unix PTY backend — `openpty`/`fork`/`ioctl`/`execve` FFI, no `libc`
//! dependency. One code path serves Linux, macOS, and the BSDs; only the
//! `ioctl` constants and `openpty`'s link target differ per OS (see [`consts`]).
//!
//! Spawn sequence: `openpty` to get a master/slave fd pair, `fork`, then in the
//! child (async-signal-safe only, between `fork` and `execve`): `setsid` to
//! start a new session, `ioctl(TIOCSCTTY)` to attach the slave as the
//! controlling terminal, `dup2` it onto stdin/stdout/stderr, `chdir`, then
//! `execve`. The parent keeps the master fd (duplicated once more so the
//! reader and the writer/resize/kill side each own an independent fd).

use super::{ExitStatus, Pty, SpawnConfig};
use std::collections::BTreeMap;
use std::env;
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex};

type Pid = c_int;

/// `ioctl`/`openpty` constants that differ per Unix flavor. Values are the
/// standard 4.4BSD-derived tty ioctl numbers; Linux uses its own fixed
/// constants instead of the `_IOW`-encoded ones the BSDs/macOS use.
mod consts {
    use super::c_ulong;
    use std::os::raw::c_int;

    #[cfg(target_os = "linux")]
    pub const TIOCSCTTY: c_ulong = 0x540E;
    #[cfg(target_os = "linux")]
    pub const TIOCSWINSZ: c_ulong = 0x5414;

    #[cfg(not(target_os = "linux"))]
    pub const TIOCSCTTY: c_ulong = 0x20007461; // _IO('t', 97)
    #[cfg(not(target_os = "linux"))]
    pub const TIOCSWINSZ: c_ulong = 0x8008_7467; // _IOW('t', 103, struct winsize)

    pub const WNOHANG: c_int = 1;
    pub const SIGKILL: c_int = 9;
    pub const F_SETFD: c_int = 2;
    pub const FD_CLOEXEC: c_int = 1;
}

use consts::{F_SETFD, FD_CLOEXEC, SIGKILL, TIOCSCTTY, TIOCSWINSZ, WNOHANG};

#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

// `openpty` lives in `libutil` on Linux and the BSDs; macOS has it in the
// default system library, so no extra `#[link]` is needed there.
#[cfg_attr(
    any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ),
    link(name = "util")
)]
unsafe extern "C" {
    fn openpty(
        amaster: *mut c_int,
        aslave: *mut c_int,
        name: *mut c_char,
        termp: *mut c_void,
        winp: *const Winsize,
    ) -> c_int;
}

unsafe extern "C" {
    fn fork() -> Pid;
    fn setsid() -> Pid;
    fn dup(fd: c_int) -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, arg: c_int) -> c_int;
    fn chdir(path: *const c_char) -> c_int;
    fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char)
    -> c_int;
    fn waitpid(pid: Pid, status: *mut c_int, options: c_int) -> Pid;
    fn poll(fds: *mut PollFd, n: Nfds, timeout: c_int) -> c_int;
    fn kill(pid: Pid, sig: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// Closes the fd with `close` on drop. `i32` is `Send`, so this struct is too.
struct OwnedFd(c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        unsafe {
            close(self.0);
        }
    }
}

/// `nfds_t`: unsigned long on linux, unsigned int on the bsds and macos.
#[cfg(target_os = "linux")]
type Nfds = c_ulong;
#[cfg(not(target_os = "linux"))]
type Nfds = u32;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x1;
/// how long the reader waits for output before it checks on the shell.
const EXIT_CHECK_MS: c_int = 200;

/// the shell's exit status, shared by the reader and the pty.
type Status = Arc<Mutex<Option<ExitStatus>>>;

/// reaps `pid` if it has exited, keeping the status for every later ask.
fn reap(pid: Pid, status: &Status) -> io::Result<Option<ExitStatus>> {
    let mut cached = status
        .lock()
        .map_err(|_| io::Error::other("pty exit status poisoned"))?;
    if let Some(status) = *cached {
        return Ok(Some(status));
    }
    let mut raw_status: c_int = 0;
    let ret = unsafe { waitpid(pid, &mut raw_status, WNOHANG) };
    if ret == 0 {
        return Ok(None);
    }
    if ret < 0 {
        // ECHILD: already reaped elsewhere: treat as exited-unknown.
        if last_error().raw_os_error() == Some(10) {
            return Ok(None);
        }
        return Err(last_error());
    }
    let decoded = decode_wait_status(raw_status);
    *cached = Some(decoded);
    Ok(Some(decoded))
}

/// reads the master. ends when every slave holder is gone, or once the
/// shell exited and its last output is read: a background job still
/// holding the slave doesn't keep the terminal open.
struct FdReader {
    fd: OwnedFd,
    pid: Pid,
    status: Status,
}

impl FdReader {
    /// true when output is waiting, within `ms`.
    fn ready(&self, ms: c_int) -> bool {
        let mut pfd = PollFd {
            fd: self.fd.0,
            events: POLLIN,
            revents: 0,
        };
        // any revents, hangup included, means read has something to say
        unsafe { poll(&mut pfd, 1, ms) > 0 && pfd.revents != 0 }
    }
}

impl io::Read for FdReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.ready(EXIT_CHECK_MS) {
                if matches!(reap(self.pid, &self.status), Ok(Some(_))) && !self.ready(0) {
                    return Ok(0);
                }
                continue;
            }
            let n = unsafe { read(self.fd.0, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = last_error();
            match err.raw_os_error() {
                Some(4) => continue,     // EINTR: retry
                Some(5) => return Ok(0), // EIO: pty slave closed (Linux EOF signal)
                _ => return Err(err),
            }
        }
    }
}

/// Build a NUL-terminated `argv`/`envp`-style pointer array from owned
/// `CString`s. The `CString` vec must outlive the returned pointer vec.
fn ptr_array(strings: &[CString]) -> Vec<*const c_char> {
    let mut ptrs: Vec<*const c_char> = strings.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(ptr::null());
    ptrs
}

/// The inherited environment with `overrides` applied, as `"KEY=value"`
/// `CString`s for `execve`.
fn build_envp(
    overrides: impl IntoIterator<Item = (OsString, OsString)>,
) -> io::Result<Vec<CString>> {
    let mut vars: BTreeMap<OsString, OsString> = env::vars_os().collect();
    for (key, value) in overrides {
        vars.insert(key, value);
    }
    vars.into_iter()
        .map(|(key, value)| {
            let mut bytes = key.into_vec();
            bytes.push(b'=');
            bytes.extend(value.into_vec());
            CString::new(bytes).map_err(|e| io::Error::other(e.to_string()))
        })
        .collect()
}

/// The default login shell: `$SHELL`, falling back to `/bin/sh`.
fn default_shell() -> PathBuf {
    env::var_os("SHELL")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// `execve` (unlike `execvp`) never searches `$PATH`, so a bare program name
/// (no `/`) needs resolving here first — otherwise `SpawnConfig { program:
/// Some("sleep".into()), .. }` would fail with `ENOENT` even though `sleep`
/// is on `$PATH`. Paths containing `/` (relative or absolute) pass through
/// unchanged, matching `execvp`'s own rule.
fn resolve_program(program: &Path) -> PathBuf {
    if program.components().count() > 1 {
        return program.to_path_buf();
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(program);
            let is_executable = fs::metadata(&candidate)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if is_executable {
                return candidate;
            }
        }
    }
    program.to_path_buf()
}

/// `-zsh` for `/bin/zsh`: a leading dash in `argv[0]` makes any shell a
/// login shell, the way `login` and the mac terminal start one. an app
/// started from the finder or a launcher has a bare `PATH`, and only a
/// login shell reads the profile that fills it in.
fn login_argv0(shell: &Path) -> Option<CString> {
    let name = shell.file_name()?.as_bytes();
    let mut dashed = Vec::with_capacity(name.len() + 1);
    dashed.push(b'-');
    dashed.extend_from_slice(name);
    CString::new(dashed).ok()
}

/// `LANG` for the shell when no locale is set, by the app or the host;
/// without one, korean and other non-ascii text breaks in the shell.
fn locale_fallback(
    var: impl Fn(&str) -> Option<OsString>,
    extra: &[(OsString, OsString)],
) -> Option<(OsString, OsString)> {
    const NAMES: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];
    let given = extra
        .iter()
        .any(|(k, v)| NAMES.iter().any(|n| k == n) && !v.is_empty());
    let inherited = NAMES.iter().any(|n| var(n).is_some_and(|v| !v.is_empty()));
    if given || inherited {
        return None;
    }
    let utf8 = if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    };
    Some((OsString::from("LANG"), OsString::from(utf8)))
}

pub(super) fn spawn(config: &SpawnConfig) -> io::Result<Box<dyn Pty>> {
    let shell = config
        .program
        .as_ref()
        .map(|p| resolve_program(Path::new(p.as_os_str())))
        .unwrap_or_else(default_shell);
    let shell_c =
        CString::new(shell.as_os_str().as_bytes()).map_err(|e| io::Error::other(e.to_string()))?;
    let arg_cs: Vec<CString> = config
        .args
        .iter()
        .map(|a| {
            CString::new(a.as_os_str().as_bytes()).map_err(|e| io::Error::other(e.to_string()))
        })
        .collect::<io::Result<_>>()?;
    let mut argv_strings = Vec::with_capacity(1 + arg_cs.len());
    // the default shell with nothing asked of it starts as a login shell
    let argv0 = (config.program.is_none() && config.args.is_empty())
        .then(|| login_argv0(&shell))
        .flatten()
        .unwrap_or_else(|| shell_c.clone());
    argv_strings.push(argv0);
    argv_strings.extend(arg_cs);
    let argv = ptr_array(&argv_strings);
    let mut overrides: Vec<(OsString, OsString)> = vec![
        (OsString::from("TERM"), OsString::from(&config.term)),
        (
            OsString::from("COLORTERM"),
            OsString::from(&config.colorterm),
        ),
    ];
    overrides.extend(locale_fallback(|n| env::var_os(n), &config.env));
    overrides.extend(config.env.iter().cloned());
    let envp_strings = build_envp(overrides)?;
    let envp = ptr_array(&envp_strings);
    let cwd_c = config
        .cwd
        .clone()
        .or_else(|| env::current_dir().ok())
        .and_then(|p| CString::new(p.as_os_str().as_bytes()).ok());

    let winsize = Winsize {
        ws_row: config.rows,
        ws_col: config.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let mut master_fd: c_int = -1;
    let mut slave_fd: c_int = -1;
    let ok = unsafe {
        openpty(
            &mut master_fd,
            &mut slave_fd,
            ptr::null_mut(),
            ptr::null_mut(),
            &winsize,
        )
    };
    if ok != 0 {
        return Err(last_error());
    }
    // `openpty` has no `O_CLOEXEC` equivalent, so without this, a fork() on
    // another thread (e.g. a concurrent `spawn` for a different Terminal)
    // racing between here and our own `fork()` below could inherit these
    // fds, keeping this pty's slave side referenced — and thus its EOF
    // never observed — for as long as that unrelated child runs. `dup2`
    // in the child below gives fd 0/1/2 their own independent (non-cloexec)
    // flags, so marking the source fds cloexec here doesn't affect them.
    unsafe {
        fcntl(master_fd, F_SETFD, FD_CLOEXEC);
        fcntl(slave_fd, F_SETFD, FD_CLOEXEC);
    }
    let master = OwnedFd(master_fd);
    let slave = OwnedFd(slave_fd);

    let pid = unsafe { fork() };
    if pid < 0 {
        return Err(last_error());
    }
    if pid == 0 {
        // Child: async-signal-safe only from here until `execve`/`_exit`.
        unsafe {
            close(master.0);
            setsid();
            ioctl(slave.0, TIOCSCTTY, 0);
            dup2(slave.0, 0);
            dup2(slave.0, 1);
            dup2(slave.0, 2);
            if slave.0 > 2 {
                close(slave.0);
            }
            if let Some(cwd) = &cwd_c {
                chdir(cwd.as_ptr());
            }
            execve(shell_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
            _exit(127);
        }
    }

    // Parent.
    drop(slave);
    unsafe {
        fcntl(master.0, F_SETFD, FD_CLOEXEC);
    }
    let reader_fd = unsafe { dup(master.0) };
    if reader_fd < 0 {
        return Err(last_error());
    }
    unsafe {
        fcntl(reader_fd, F_SETFD, FD_CLOEXEC);
    }

    Ok(Box::new(InHousePty {
        reader: Mutex::new(Some(OwnedFd(reader_fd))),
        master,
        pid,
        exit_status: Arc::new(Mutex::new(None)),
        input_closed: Mutex::new(false),
    }))
}

struct InHousePty {
    reader: Mutex<Option<OwnedFd>>,
    master: OwnedFd,
    pid: Pid,
    exit_status: Status,
    input_closed: Mutex<bool>,
}

impl Pty for InHousePty {
    fn take_reader(&mut self) -> Option<Box<dyn io::Read + Send>> {
        let fd = self.reader.lock().ok()?.take()?;
        Some(Box::new(FdReader {
            fd,
            pid: self.pid,
            status: self.exit_status.clone(),
        }))
    }

    fn write(&self, data: &[u8]) -> io::Result<()> {
        if *self
            .input_closed
            .lock()
            .map_err(|_| io::Error::other("pty input-closed flag poisoned"))?
        {
            return Err(io::Error::other("pty input already closed"));
        }
        let mut offset = 0;
        while offset < data.len() {
            let chunk = &data[offset..];
            let n = unsafe { write(self.master.0, chunk.as_ptr() as *const c_void, chunk.len()) };
            if n < 0 {
                let err = last_error();
                if err.raw_os_error() == Some(4) {
                    continue; // EINTR: retry
                }
                return Err(err);
            }
            offset += n as usize;
        }
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let ok = unsafe { ioctl(self.master.0, TIOCSWINSZ, &winsize) };
        if ok != 0 {
            return Err(last_error());
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        reap(self.pid, &self.exit_status)
    }

    fn kill(&self) -> io::Result<()> {
        // once reaped the pid may belong to someone else now: never signal it
        if self.exit_status.lock().is_ok_and(|s| s.is_some()) {
            return Ok(());
        }
        // The trait contract is forceful termination, so signal `SIGKILL`
        // directly rather than the graceful-then-forced two-step a shell
        // would normally get.
        let ok = unsafe { kill(self.pid, SIGKILL) };
        if ok != 0 {
            let err = last_error();
            // ESRCH: already exited; not an error from the caller's view.
            if err.raw_os_error() != Some(3) {
                return Err(err);
            }
        }
        Ok(())
    }

    fn close_input(&self) -> io::Result<()> {
        let mut closed = self
            .input_closed
            .lock()
            .map_err(|_| io::Error::other("pty input-closed flag poisoned"))?;
        if *closed {
            return Ok(());
        }
        // Closing the master fd would tear down the whole session (and the
        // reader side with it), so EOF is signalled the way a real terminal
        // line discipline does: by sending the EOF control character.
        const VEOF: u8 = 0x04; // Ctrl-D
        let n = unsafe { write(self.master.0, [VEOF].as_ptr() as *const c_void, 1) };
        *closed = true;
        if n < 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

unsafe impl Send for InHousePty {}
// SAFETY: `master` is a plain fd that `write`, `ioctl` and `kill` use through
// thread-safe syscalls; the rest of the state sits behind mutexes.
unsafe impl Sync for InHousePty {}

impl Drop for InHousePty {
    fn drop(&mut self) {
        if self.exit_status.lock().is_ok_and(|s| s.is_some()) {
            // already reaped; the pid is not ours any more
            return;
        }
        let _ = self.kill();
        let mut status: c_int = 0;
        unsafe {
            waitpid(self.pid, &mut status, 0);
        }
    }
}

/// Decode a `waitpid` status using the wait-status encoding shared by Linux,
/// macOS, and the BSDs (low 7 bits: signal number, or 0 for normal exit;
/// next byte up: exit code).
fn decode_wait_status(status: c_int) -> ExitStatus {
    let signal = status & 0x7f;
    if signal == 0 {
        ExitStatus::Code((status >> 8) & 0xff)
    } else {
        ExitStatus::Signal(signal)
    }
}

#[cfg(test)]
mod tests {
    use super::decode_wait_status;
    use super::{locale_fallback, login_argv0};
    use crate::pty::{ExitStatus, SpawnConfig, spawn};
    use std::ffi::OsString;
    use std::io::Read;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn output_ends_when_the_shell_exits_even_with_a_job_left() {
        let mut pty = spawn(&SpawnConfig {
            program: Some("/bin/sh".into()),
            args: vec!["-c".into(), "sleep 30 & echo bye".into()],
            ..SpawnConfig::default()
        })
        .expect("spawns");
        let mut reader = pty.take_reader().expect("reader");
        let start = Instant::now();
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = reader.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert!(String::from_utf8_lossy(&out).contains("bye"));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(pty.try_wait().ok().flatten(), Some(ExitStatus::Code(0)));
    }

    #[test]
    fn decodes_normal_exit() {
        assert_eq!(decode_wait_status(0), ExitStatus::Code(0));
        assert_eq!(decode_wait_status(2 << 8), ExitStatus::Code(2));
    }

    #[test]
    fn decodes_signal_termination() {
        assert_eq!(decode_wait_status(9), ExitStatus::Signal(9));
    }

    #[test]
    fn the_default_shell_runs_as_a_login_shell() {
        let argv0 = login_argv0(Path::new("/bin/zsh")).expect("a name");
        assert_eq!(argv0.as_bytes(), b"-zsh");
        assert!(login_argv0(Path::new("/")).is_none());
    }

    #[test]
    fn a_locale_is_filled_in_only_when_none_is_set() {
        let none = |_: &str| None;
        let (key, value) = locale_fallback(none, &[]).expect("filled in");
        assert_eq!(key, "LANG");
        assert!(value.to_string_lossy().ends_with("UTF-8"));
        let host = |n: &str| (n == "LC_CTYPE").then(|| OsString::from("ko_KR.UTF-8"));
        assert!(
            locale_fallback(host, &[]).is_none(),
            "the host's locale wins"
        );
        let app = [(OsString::from("LC_ALL"), OsString::from("C"))];
        assert!(
            locale_fallback(none, &app).is_none(),
            "the app's locale wins"
        );
        let empty = |n: &str| (n == "LANG").then(OsString::new);
        assert!(
            locale_fallback(empty, &[]).is_some(),
            "an empty LANG is none"
        );
    }
}
