//! COM ports through overlapped io, so a read waiting for bytes never holds
//! up a write. settings go in a DCB, ports come from the registry.

use std::ffi::c_void;
use std::io;
use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use super::{Flow, Parity, SerialConfig, StopBits};

type Handle = *mut c_void;
type Bool = i32;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const ERROR_IO_PENDING: i32 = 997;
const MAXDWORD: u32 = u32::MAX;

const SETRTS: u32 = 3;
const CLRRTS: u32 = 4;
const SETDTR: u32 = 5;
const CLRDTR: u32 = 6;
const SETBREAK: u32 = 8;
const CLRBREAK: u32 = 9;
const PURGE_RXCLEAR: u32 = 0x0008;
const PURGE_TXCLEAR: u32 = 0x0004;

const HKEY_LOCAL_MACHINE: Handle = 0x8000_0002_u32 as isize as Handle;
const KEY_READ: u32 = 0x2_0019;
const REG_SZ: u32 = 1;
const ERROR_NO_MORE_ITEMS: i32 = 259;

/// how long one read waits for a first byte before it looks at close.
const READ_WAIT_MS: u32 = 100;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: Handle,
}

#[repr(C)]
#[derive(Default)]
struct Dcb {
    length: u32,
    baud: u32,
    /// fBinary, fParity, flow and line bits; see [`dcb_flags`].
    flags: u32,
    reserved: u16,
    xon_lim: u16,
    xoff_lim: u16,
    byte_size: u8,
    parity: u8,
    stop_bits: u8,
    xon_char: i8,
    xoff_char: i8,
    error_char: i8,
    eof_char: i8,
    evt_char: i8,
    reserved1: u16,
}

#[repr(C)]
struct CommTimeouts {
    read_interval: u32,
    read_multiplier: u32,
    read_constant: u32,
    write_multiplier: u32,
    write_constant: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        creation: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn CloseHandle(h: Handle) -> Bool;
    fn ReadFile(h: Handle, buf: *mut u8, len: u32, read: *mut u32, ov: *mut c_void) -> Bool;
    fn WriteFile(h: Handle, buf: *const u8, len: u32, written: *mut u32, ov: *mut c_void) -> Bool;
    fn GetOverlappedResult(h: Handle, ov: *mut Overlapped, n: *mut u32, wait: Bool) -> Bool;
    fn CancelIoEx(h: Handle, ov: *mut Overlapped) -> Bool;
    fn CreateEventW(attrs: *mut c_void, manual: Bool, initial: Bool, name: *const u16) -> Handle;
    fn GetCommState(h: Handle, dcb: *mut Dcb) -> Bool;
    fn SetCommState(h: Handle, dcb: *const Dcb) -> Bool;
    fn SetCommTimeouts(h: Handle, t: *const CommTimeouts) -> Bool;
    fn SetupComm(h: Handle, in_queue: u32, out_queue: u32) -> Bool;
    fn PurgeComm(h: Handle, flags: u32) -> Bool;
    fn EscapeCommFunction(h: Handle, func: u32) -> Bool;
    fn GetLastError() -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(key: Handle, sub: *const u16, options: u32, sam: u32, out: *mut Handle)
    -> i32;
    fn RegEnumValueW(
        key: Handle,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// an event handle closed on drop.
struct Event(Handle);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: plain call; null attributes and name are allowed.
        let h = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if h.is_null() {
            return Err(last_error());
        }
        Ok(Self(h))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it once.
        unsafe { CloseHandle(self.0) };
    }
}

pub(super) struct Port {
    handle: Handle,
    /// one event per side; a read and a write each run at most one at a
    /// time, the mutexes make sure.
    reading: Mutex<Event>,
    writing: Mutex<Event>,
}

// SAFETY: the handle is a kernel object usable from any thread; the events
// are only touched under their mutex.
unsafe impl Send for Port {}
// SAFETY: as above.
unsafe impl Sync for Port {}

/// the bits of DCB's bit field for `config`.
fn dcb_flags(config: &SerialConfig) -> u32 {
    const BINARY: u32 = 1;
    const PARITY: u32 = 1 << 1;
    const OUTX_CTS: u32 = 1 << 2;
    const DTR_ENABLE: u32 = 1 << 4;
    const TX_CONTINUE_ON_XOFF: u32 = 1 << 7;
    const OUTX: u32 = 1 << 8;
    const INX: u32 = 1 << 9;
    const RTS_ENABLE: u32 = 1 << 12;
    const RTS_HANDSHAKE: u32 = 2 << 12;
    let mut flags = BINARY | DTR_ENABLE;
    if config.parity != Parity::None {
        flags |= PARITY;
    }
    match config.flow {
        Flow::None => flags |= RTS_ENABLE,
        Flow::Software => flags |= RTS_ENABLE | OUTX | INX | TX_CONTINUE_ON_XOFF,
        Flow::Hardware => flags |= OUTX_CTS | RTS_HANDSHAKE,
    }
    flags
}

fn fill_dcb(dcb: &mut Dcb, config: &SerialConfig) {
    dcb.length = size_of::<Dcb>() as u32;
    dcb.baud = config.baud;
    dcb.flags = dcb_flags(config);
    dcb.byte_size = config.data_bits;
    dcb.parity = match config.parity {
        Parity::None => 0,
        Parity::Odd => 1,
        Parity::Even => 2,
        Parity::Mark => 3,
        Parity::Space => 4,
    };
    dcb.stop_bits = match config.stop_bits {
        StopBits::One => 0,
        StopBits::OnePointFive => 1,
        StopBits::Two => 2,
    };
    dcb.xon_char = 0x11;
    dcb.xoff_char = 0x13;
    dcb.xon_lim = 2048;
    dcb.xoff_lim = 512;
}

impl Port {
    pub(super) fn open(config: &SerialConfig) -> io::Result<Self> {
        // `\\.\COM10`: the plain name only reaches COM1 to COM9
        let path = if config.port.starts_with(r"\\") {
            config.port.clone()
        } else {
            format!(r"\\.\{}", config.port)
        };
        let name = wide(&path);
        // SAFETY: `name` is nul terminated and lives across the call.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        let port = Self {
            handle,
            reading: Mutex::new(Event::new()?),
            writing: Mutex::new(Event::new()?),
        };
        port.setup(config)?;
        Ok(port)
    }

    fn setup(&self, config: &SerialConfig) -> io::Result<()> {
        let mut dcb = Dcb {
            length: size_of::<Dcb>() as u32,
            ..Dcb::default()
        };
        // SAFETY: the handle is open and `dcb` is a valid DCB.
        unsafe {
            SetupComm(self.handle, 1 << 16, 1 << 16);
            if GetCommState(self.handle, &mut dcb) == 0 {
                return Err(last_error());
            }
        }
        fill_dcb(&mut dcb, config);
        // a read returns as soon as a byte is in, or after the wait
        let timeouts = CommTimeouts {
            read_interval: MAXDWORD,
            read_multiplier: MAXDWORD,
            read_constant: READ_WAIT_MS,
            write_multiplier: 0,
            write_constant: 0,
        };
        // SAFETY: valid handle and structs.
        unsafe {
            if SetCommState(self.handle, &dcb) == 0 {
                return Err(last_error());
            }
            if SetCommTimeouts(self.handle, &timeouts) == 0 {
                return Err(last_error());
            }
            PurgeComm(self.handle, PURGE_RXCLEAR | PURGE_TXCLEAR);
        }
        Ok(())
    }

    /// runs one overlapped read or write to its end.
    fn transfer(&self, event: &Event, write: bool, ptr: *mut u8, len: u32) -> io::Result<usize> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: event.0,
        };
        let mut n = 0u32;
        // SAFETY: `ptr` and `len` describe a live buffer, and `ov` stays put
        // until GetOverlappedResult waited the call out.
        unsafe {
            let ok = if write {
                WriteFile(self.handle, ptr, len, &mut n, (&raw mut ov).cast())
            } else {
                ReadFile(self.handle, ptr, len, &mut n, (&raw mut ov).cast())
            };
            if ok == 0 && GetLastError() as i32 != ERROR_IO_PENDING {
                return Err(last_error());
            }
            if GetOverlappedResult(self.handle, &mut ov, &mut n, 1) == 0 {
                return Err(last_error());
            }
        }
        Ok(n as usize)
    }

    /// bytes in, or 0 after a short wait with none.
    pub(super) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let event = self
            .reading
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?;
        let len = buf.len().min(1 << 20) as u32;
        self.transfer(&event, false, buf.as_mut_ptr(), len)
    }

    pub(super) fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        let event = self
            .writing
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?;
        while !data.is_empty() {
            let len = data.len().min(1 << 20) as u32;
            let n = self.transfer(&event, true, data.as_ptr().cast_mut(), len)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "port took nothing",
                ));
            }
            data = &data[n..];
        }
        Ok(())
    }

    fn escape(&self, func: u32) -> io::Result<()> {
        // SAFETY: valid handle.
        if unsafe { EscapeCommFunction(self.handle, func) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    pub(super) fn set_dtr(&self, on: bool) -> io::Result<()> {
        self.escape(if on { SETDTR } else { CLRDTR })
    }

    pub(super) fn set_rts(&self, on: bool) -> io::Result<()> {
        self.escape(if on { SETRTS } else { CLRRTS })
    }

    pub(super) fn send_break(&self) -> io::Result<()> {
        self.escape(SETBREAK)?;
        thread::sleep(Duration::from_millis(250));
        self.escape(CLRBREAK)
    }

    /// ends any read or write in flight; they fail and the caller sees the
    /// port closed.
    pub(super) fn cancel(&self) {
        // SAFETY: valid handle; a null overlapped cancels all of ours.
        unsafe { CancelIoEx(self.handle, ptr::null_mut()) };
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: last owner; nothing is in flight once every Arc is gone.
        unsafe { CloseHandle(self.handle) };
    }
}

/// `COMn` names from `HARDWARE\DEVICEMAP\SERIALCOMM`.
pub(super) fn ports() -> Vec<String> {
    let mut out = Vec::new();
    let sub = wide(r"HARDWARE\DEVICEMAP\SERIALCOMM");
    let mut key: Handle = ptr::null_mut();
    // SAFETY: `sub` is nul terminated; `key` is written on success.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub.as_ptr(), 0, KEY_READ, &mut key) } != 0 {
        return out;
    }
    for index in 0..256 {
        let mut name = [0u16; 256];
        let mut name_len = name.len() as u32;
        let mut data = [0u8; 256];
        let mut data_len = data.len() as u32;
        let mut kind = 0u32;
        // SAFETY: the buffers and their lengths match.
        let status = unsafe {
            RegEnumValueW(
                key,
                index,
                name.as_mut_ptr(),
                &mut name_len,
                ptr::null_mut(),
                &mut kind,
                data.as_mut_ptr(),
                &mut data_len,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != 0 || kind != REG_SZ {
            continue;
        }
        let units: Vec<u16> = data[..(data_len as usize).min(data.len())]
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .take_while(|&u| u != 0)
            .collect();
        if let Ok(port) = String::from_utf16(&units)
            && !port.is_empty()
        {
            out.push(port);
        }
    }
    // SAFETY: opened above.
    unsafe { RegCloseKey(key) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dcb_carries_the_config() {
        let config = SerialConfig {
            port: "COM1".to_owned(),
            baud: 250_000,
            data_bits: 7,
            parity: Parity::Even,
            stop_bits: StopBits::Two,
            flow: Flow::Hardware,
        };
        let mut dcb = Dcb::default();
        fill_dcb(&mut dcb, &config);
        assert_eq!(dcb.length, 28);
        assert_eq!(
            (dcb.baud, dcb.byte_size, dcb.parity, dcb.stop_bits),
            (250_000, 7, 2, 2)
        );
        // binary, parity, cts out, dtr on, rts handshake
        assert_eq!(dcb.flags, 1 | 2 | 4 | 16 | (2 << 12));
        let soft = SerialConfig {
            flow: Flow::Software,
            parity: Parity::None,
            ..config
        };
        fill_dcb(&mut dcb, &soft);
        assert_eq!(dcb.flags, 1 | 16 | 128 | 256 | 512 | (1 << 12));
        assert_eq!(
            size_of::<Overlapped>(),
            if cfg!(target_pointer_width = "64") {
                32
            } else {
                20
            }
        );
    }
}
