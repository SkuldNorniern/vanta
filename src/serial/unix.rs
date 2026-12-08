//! tty devices set raw through termios. linux takes any baud through
//! termios2, macos through IOSSIOSPEED.

use std::ffi::{CString, c_int, c_ulong, c_void};
use std::fs;
use std::io;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Flow, Parity, SerialConfig, StopBits};

#[cfg(target_os = "linux")]
mod sys {
    pub type Flag = u32;
    pub const NCCS: usize = 32;
    pub const O_NOCTTY: i32 = 0o400;
    pub const O_NONBLOCK: i32 = 0o4000;
    pub const O_CLOEXEC: i32 = 0o2_000_000;
    pub const CSIZE: Flag = 0o60;
    pub const CS5: Flag = 0;
    pub const CS6: Flag = 0o20;
    pub const CS7: Flag = 0o40;
    pub const CS8: Flag = 0o60;
    pub const CSTOPB: Flag = 0o100;
    pub const CREAD: Flag = 0o200;
    pub const PARENB: Flag = 0o400;
    pub const PARODD: Flag = 0o1000;
    pub const CLOCAL: Flag = 0o4000;
    pub const CRTSCTS: Flag = 0o20_000_000_000;
    pub const CMSPAR: Flag = 0o10_000_000_000;
    pub const IXON: Flag = 0o2000;
    pub const IXOFF: Flag = 0o10000;
    pub const VTIME: usize = 5;
    pub const VMIN: usize = 6;
    pub const TIOCEXCL: u64 = 0x540C;
    pub const TIOCMBIS: u64 = 0x5416;
    pub const TIOCMBIC: u64 = 0x5417;
    pub const CBAUD: Flag = 0o10017;
    pub const BOTHER: Flag = 0o10000;
    pub const TCGETS2: u64 = 0x802C_542A;
    pub const TCSETS2: u64 = 0x402C_542B;
}

#[cfg(target_os = "macos")]
mod sys {
    pub type Flag = u64;
    pub const NCCS: usize = 20;
    pub const O_NOCTTY: i32 = 0x20000;
    pub const O_NONBLOCK: i32 = 0x4;
    pub const O_CLOEXEC: i32 = 0x0100_0000;
    pub const CSIZE: Flag = 0x300;
    pub const CS5: Flag = 0;
    pub const CS6: Flag = 0x100;
    pub const CS7: Flag = 0x200;
    pub const CS8: Flag = 0x300;
    pub const CSTOPB: Flag = 0x400;
    pub const CREAD: Flag = 0x800;
    pub const PARENB: Flag = 0x1000;
    pub const PARODD: Flag = 0x2000;
    pub const CLOCAL: Flag = 0x8000;
    pub const CRTSCTS: Flag = 0x30000;
    pub const CMSPAR: Flag = 0;
    pub const IXON: Flag = 0x200;
    pub const IXOFF: Flag = 0x400;
    pub const VMIN: usize = 16;
    pub const VTIME: usize = 17;
    pub const TIOCEXCL: u64 = 0x2000_740D;
    pub const TIOCMBIS: u64 = 0x8004_746C;
    pub const TIOCMBIC: u64 = 0x8004_746B;
    pub const IOSSIOSPEED: u64 = 0x8008_5402;
}

use sys::*;

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    iflag: Flag,
    oflag: Flag,
    cflag: Flag,
    lflag: Flag,
    #[cfg(target_os = "linux")]
    line: u8,
    cc: [u8; NCCS],
    ispeed: Flag,
    ospeed: Flag,
}

/// linux's termios2: the speeds are plain numbers with BOTHER.
#[cfg(target_os = "linux")]
#[repr(C)]
struct Termios2 {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; 19],
    ispeed: u32,
    ospeed: u32,
}

const POLLIN: i16 = 0x1;
const POLLOUT: i16 = 0x4;
const POLLERR: i16 = 0x8;
const POLLHUP: i16 = 0x10;
const POLLNVAL: i16 = 0x20;
const TIOCM_DTR: c_int = 0x002;
const TIOCM_RTS: c_int = 0x004;
const TCSANOW: c_int = 0;
const TCIOFLUSH: c_int = 2;
const EAGAIN_LINUX: i32 = 11;
const EAGAIN_MAC: i32 = 35;
/// how long one read waits for bytes before it looks at close.
const READ_WAIT_MS: c_int = 100;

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

unsafe extern "C" {
    fn open(path: *const i8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn poll(fds: *mut PollFd, n: Nfds, timeout: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int;
    fn tcsetattr(fd: c_int, action: c_int, t: *const Termios) -> c_int;
    fn tcflush(fd: c_int, queue: c_int) -> c_int;
    fn tcsendbreak(fd: c_int, duration: c_int) -> c_int;
    fn cfmakeraw(t: *mut Termios);
    #[cfg(target_os = "macos")]
    fn cfsetspeed(t: *mut Termios, speed: Flag) -> c_int;
}

fn would_block(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(EAGAIN_LINUX | EAGAIN_MAC))
}

fn check(rc: c_int) -> io::Result<()> {
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// the control flags for `config`, on top of `cflag`.
fn control_flags(cflag: Flag, config: &SerialConfig) -> Flag {
    let mut c = cflag & !(CSIZE | CSTOPB | PARENB | PARODD | CMSPAR | CRTSCTS);
    c |= CREAD | CLOCAL;
    c |= match config.data_bits {
        5 => CS5,
        6 => CS6,
        7 => CS7,
        _ => CS8,
    };
    if config.stop_bits == StopBits::Two {
        c |= CSTOPB;
    }
    c |= match config.parity {
        Parity::None => 0,
        Parity::Even => PARENB,
        Parity::Odd => PARENB | PARODD,
        Parity::Mark => PARENB | PARODD | CMSPAR,
        Parity::Space => PARENB | CMSPAR,
    };
    if config.flow == Flow::Hardware {
        c |= CRTSCTS;
    }
    c
}

pub(super) struct Port {
    fd: c_int,
    closed: AtomicBool,
}

impl Port {
    pub(super) fn open(config: &SerialConfig) -> io::Result<Self> {
        let path = CString::new(config.port.as_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in port name"))?;
        // SAFETY: `path` is nul terminated.
        let fd = unsafe { open(path.as_ptr(), 2 | O_NOCTTY | O_NONBLOCK | O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let port = Self {
            fd,
            closed: AtomicBool::new(false),
        };
        // SAFETY: open fd; nobody else opens it while we hold it
        unsafe { ioctl(fd, TIOCEXCL as c_ulong) };
        port.setup(config)?;
        Ok(port)
    }

    fn setup(&self, config: &SerialConfig) -> io::Result<()> {
        // SAFETY: zeroed termios is a valid out buffer.
        let mut t: Termios = unsafe { mem::zeroed() };
        // SAFETY: open fd, valid struct.
        check(unsafe { tcgetattr(self.fd, &mut t) })?;
        // SAFETY: valid struct.
        unsafe { cfmakeraw(&mut t) };
        t.cflag = control_flags(t.cflag, config);
        t.iflag &= !(IXON | IXOFF);
        if config.flow == Flow::Software {
            t.iflag |= IXON | IXOFF;
        }
        t.cc[VMIN] = 0;
        t.cc[VTIME] = 0;
        #[cfg(target_os = "macos")]
        let standard = matches!(
            config.baud,
            50 | 75
                | 110
                | 134
                | 150
                | 200
                | 300
                | 600
                | 1200
                | 1800
                | 2400
                | 4800
                | 9600
                | 19200
                | 38400
                | 57600
                | 115_200
                | 230_400
        );
        #[cfg(target_os = "macos")]
        if standard {
            // SAFETY: valid struct.
            check(unsafe { cfsetspeed(&mut t, Flag::from(config.baud)) })?;
        }
        // SAFETY: open fd, valid struct.
        check(unsafe { tcsetattr(self.fd, TCSANOW, &t) })?;
        #[cfg(target_os = "macos")]
        if !standard {
            let speed = Flag::from(config.baud);
            // SAFETY: IOSSIOSPEED takes a pointer to a speed_t.
            check(unsafe { ioctl(self.fd, IOSSIOSPEED as c_ulong, &speed) })?;
        }
        #[cfg(target_os = "linux")]
        self.set_baud(config.baud)?;
        // SAFETY: open fd.
        unsafe { tcflush(self.fd, TCIOFLUSH) };
        Ok(())
    }

    /// any baud, through termios2.
    #[cfg(target_os = "linux")]
    fn set_baud(&self, baud: u32) -> io::Result<()> {
        // SAFETY: zeroed termios2 is a valid out buffer.
        let mut t: Termios2 = unsafe { mem::zeroed() };
        // SAFETY: TCGETS2 fills a termios2.
        check(unsafe { ioctl(self.fd, TCGETS2 as c_ulong, &mut t) })?;
        t.cflag = (t.cflag & !CBAUD) | BOTHER;
        t.cflag &= !(CBAUD << 16);
        t.cflag |= BOTHER << 16;
        t.ispeed = baud;
        t.ospeed = baud;
        // SAFETY: TCSETS2 reads a termios2.
        check(unsafe { ioctl(self.fd, TCSETS2 as c_ulong, &t) })
    }

    /// waits up to `ms` for `events`; true when ready.
    fn wait(&self, events: i16, ms: c_int) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd: self.fd,
            events,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let rc = unsafe { poll(&mut pfd, 1, ms) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(e);
        }
        if pfd.revents & (POLLHUP | POLLERR | POLLNVAL) != 0 && pfd.revents & events == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "port went away"));
        }
        Ok(rc > 0)
    }

    pub(super) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) || !self.wait(POLLIN, READ_WAIT_MS)? {
            return Ok(0);
        }
        // SAFETY: `buf` is valid for its length.
        let n = unsafe { read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if would_block(&e) || e.kind() == io::ErrorKind::Interrupted {
                Ok(0)
            } else {
                Err(e)
            };
        }
        if n == 0 {
            // readable with nothing to read: the device is gone
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "port went away"));
        }
        Ok(n as usize)
    }

    pub(super) fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "port closed"));
            }
            // SAFETY: `data` is valid for its length.
            let n = unsafe { write(self.fd, data.as_ptr().cast(), data.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if would_block(&e) || e.kind() == io::ErrorKind::Interrupted {
                    self.wait(POLLOUT, READ_WAIT_MS)?;
                    continue;
                }
                return Err(e);
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    fn modem(&self, bit: c_int, on: bool) -> io::Result<()> {
        let request = if on { TIOCMBIS } else { TIOCMBIC };
        // SAFETY: TIOCMBIS/TIOCMBIC take a pointer to an int.
        check(unsafe { ioctl(self.fd, request as c_ulong, &bit) })
    }

    pub(super) fn set_dtr(&self, on: bool) -> io::Result<()> {
        self.modem(TIOCM_DTR, on)
    }

    pub(super) fn set_rts(&self, on: bool) -> io::Result<()> {
        self.modem(TIOCM_RTS, on)
    }

    pub(super) fn send_break(&self) -> io::Result<()> {
        // SAFETY: open fd; 0 is the standard length.
        check(unsafe { tcsendbreak(self.fd, 0) })
    }

    /// the reader sees it within one wait.
    pub(super) fn cancel(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: last owner of the fd.
        unsafe { close(self.fd) };
    }
}

/// `/dev` names of ports with real hardware behind them.
pub(super) fn ports() -> Vec<String> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        if let Ok(dir) = fs::read_dir("/dev") {
            for entry in dir.flatten().take(4096) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("cu.") {
                    out.push(format!("/dev/{name}"));
                }
            }
        }
    } else if let Ok(dir) = fs::read_dir("/sys/class/tty") {
        // a tty with a device link is a port; the console and ptys have none
        for entry in dir.flatten().take(4096) {
            if entry.path().join("device").exists() {
                let name = entry.file_name().to_string_lossy().into_owned();
                out.push(format!("/dev/{name}"));
            }
        }
    }
    out
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::{SerialConfig, open};
    use super::*;
    use crate::pty::Pty;
    use std::ffi::CStr;
    use std::io::Read;

    unsafe extern "C" {
        fn posix_openpt(flags: c_int) -> c_int;
        fn grantpt(fd: c_int) -> c_int;
        fn unlockpt(fd: c_int) -> c_int;
        fn ptsname(fd: c_int) -> *const i8;
    }

    /// a pty stands in for a port: its far end plays the device.
    fn device() -> (c_int, String) {
        // SAFETY: plain calls on the fd we just got.
        unsafe {
            let master = posix_openpt(2 | O_NOCTTY);
            assert!(master >= 0);
            assert_eq!(grantpt(master), 0);
            assert_eq!(unlockpt(master), 0);
            let name = CStr::from_ptr(ptsname(master))
                .to_string_lossy()
                .into_owned();
            (master, name)
        }
    }

    #[test]
    fn bytes_go_both_ways_raw_at_any_baud() {
        let (master, path) = device();
        let mut serial = open(&SerialConfig {
            port: path,
            baud: 250_000,
            data_bits: 7,
            parity: Parity::Even,
            ..SerialConfig::default()
        })
        .expect("opens");
        let mut reader = serial.take_reader().expect("reader");
        // raw: no echo, no cr to nl, ctrl chars pass
        let sent = b"hi\r\x03\x7f";
        // SAFETY: valid buffer.
        unsafe { write(master, sent.as_ptr().cast(), sent.len()) };
        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        while got.len() < sent.len() {
            let n = reader.read(&mut buf).expect("reads");
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, sent);
        serial.write(b"ok\n").expect("writes");
        let mut back = [0u8; 8];
        // SAFETY: valid buffer.
        let n = unsafe { read(master, back.as_mut_ptr().cast(), back.len()) };
        assert_eq!(&back[..n as usize], b"ok\n");
        serial.kill().expect("closes");
        assert_eq!(reader.read(&mut buf).expect("ends"), 0);
        assert!(!serial.is_running());
        // SAFETY: ours.
        unsafe { close(master) };
    }
}
