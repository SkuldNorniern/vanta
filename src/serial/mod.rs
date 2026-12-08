//! serial ports as a terminal backend: a COM port on windows, a tty device
//! on linux and macos. [`open`] gives a [`Serial`], which is a [`Pty`] so
//! [`crate::Terminal::attach`] takes it like a shell.
//!
//! any baud the driver takes, 5 to 8 data bits, every parity and stop bit
//! the platform has, rts/cts or xon/xoff flow, dtr, rts and break.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::pty::{ExitStatus, Pty};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
    /// always 1; not on macos.
    Mark,
    /// always 0; not on macos.
    Space,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopBits {
    #[default]
    One,
    /// windows only, and only with 5 data bits.
    OnePointFive,
    Two,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flow {
    #[default]
    None,
    /// xon/xoff.
    Software,
    /// rts/cts.
    Hardware,
}

/// how to open a port. the default is 115200 8N1 with no flow control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialConfig {
    /// `COM3` on windows; `/dev/ttyUSB0` or `/dev/cu.usbserial-1` elsewhere.
    pub port: String,
    pub baud: u32,
    /// 5 to 8.
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow: Flow,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud: 115_200,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow: Flow::None,
        }
    }
}

impl SerialConfig {
    /// the same checks on every platform, before anything is opened.
    fn check(&self) -> io::Result<()> {
        let bad = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_owned()));
        if self.port.is_empty() || self.port.contains('\0') {
            return bad("no port named");
        }
        if self.baud == 0 {
            return bad("baud must be above 0");
        }
        if !(5..=8).contains(&self.data_bits) {
            return bad("data bits must be 5 to 8");
        }
        if self.stop_bits == StopBits::OnePointFive && (cfg!(unix) || self.data_bits != 5) {
            return bad("1.5 stop bits only on windows with 5 data bits");
        }
        if cfg!(target_os = "macos") && matches!(self.parity, Parity::Mark | Parity::Space) {
            return bad("mark and space parity are not on macos");
        }
        Ok(())
    }
}

/// the ports this machine has, by the name [`SerialConfig::port`] takes.
/// empty when none or when they can't be listed.
pub fn ports() -> Vec<String> {
    let mut names = sys::ports();
    names.sort_by(|a, b| natural(a).cmp(&natural(b)));
    names.dedup();
    names
}

/// `COM10` after `COM9`: the text, then the number at its end.
fn natural(name: &str) -> (&str, u64) {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (head, tail) = name.split_at(name.len() - digits);
    (head, tail.parse().unwrap_or(0))
}

/// opens `config.port`.
///
/// # Errors
///
/// fails on a bad config, a port that is not there or is in use, or
/// settings the driver turns down.
pub fn open(config: &SerialConfig) -> io::Result<Serial> {
    config.check()?;
    let port = Arc::new(sys::Port::open(config)?);
    Ok(Serial {
        line: Line {
            port,
            closed: Arc::new(AtomicBool::new(false)),
        },
        reader_taken: false,
    })
}

/// the port and whether it was closed, shared by the reader, the writer
/// and any [`Line`] handed out.
#[derive(Clone)]
pub struct Line {
    port: Arc<sys::Port>,
    closed: Arc<AtomicBool>,
}

impl Line {
    /// raise or drop dtr.
    pub fn set_dtr(&self, on: bool) -> io::Result<()> {
        self.port.set_dtr(on)
    }

    /// raise or drop rts. with hardware flow the driver owns rts.
    pub fn set_rts(&self, on: bool) -> io::Result<()> {
        self.port.set_rts(on)
    }

    /// holds the line in break for a moment (about a quarter second).
    pub fn send_break(&self) -> io::Result<()> {
        self.port.send_break()
    }

    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    /// stops reads and writes; the reader sees the end.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.port.cancel();
        }
    }
}

/// an open serial port.
pub struct Serial {
    line: Line,
    reader_taken: bool,
}

impl Serial {
    /// a handle for dtr, rts and break that still works once the port is
    /// inside a [`crate::Terminal`].
    pub fn line(&self) -> Line {
        self.line.clone()
    }
}

struct Reader(Line);

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // the port read waits a short while each time, so a close is seen
        while self.0.is_open() {
            match self.0.port.read(buf) {
                Ok(0) => {}
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) if !self.0.is_open() => break,
                Err(e) => {
                    self.0.close();
                    return Err(e);
                }
            }
        }
        Ok(0)
    }
}

impl Pty for Serial {
    fn take_reader(&mut self) -> Option<Box<dyn Read + Send>> {
        if self.reader_taken {
            return None;
        }
        self.reader_taken = true;
        Some(Box::new(Reader(self.line.clone())))
    }

    fn write(&self, data: &[u8]) -> io::Result<()> {
        if !self.line.is_open() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "port closed"));
        }
        self.line.port.write_all(data)
    }

    /// a serial line has no size.
    fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.line.is_open()
    }

    fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        Ok((!self.line.is_open()).then_some(ExitStatus::Code(0)))
    }

    fn kill(&self) -> io::Result<()> {
        self.line.close();
        Ok(())
    }

    /// a port can't half close; this closes it.
    fn close_input(&self) -> io::Result<()> {
        self.line.close();
        Ok(())
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        self.line.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_configs_fail_before_opening() {
        let base = SerialConfig {
            port: "nope".to_owned(),
            ..SerialConfig::default()
        };
        let cases = [
            SerialConfig {
                port: String::new(),
                ..base.clone()
            },
            SerialConfig {
                baud: 0,
                ..base.clone()
            },
            SerialConfig {
                data_bits: 9,
                ..base.clone()
            },
            SerialConfig {
                stop_bits: StopBits::OnePointFive,
                ..base.clone()
            },
        ];
        for config in cases {
            let err = open(&config).err().expect("refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{config:?}");
        }
    }

    #[test]
    fn a_missing_port_is_an_error() {
        let config = SerialConfig {
            port: if cfg!(windows) {
                "COM250".to_owned()
            } else {
                "/dev/vanta-no-such-port".to_owned()
            },
            ..SerialConfig::default()
        };
        assert!(open(&config).is_err());
    }

    #[test]
    fn ports_sort_by_number() {
        let mut names = vec!["COM10", "COM2", "COM1", "/dev/ttyUSB10", "/dev/ttyUSB9"];
        names.sort_by(|a, b| natural(a).cmp(&natural(b)));
        assert_eq!(
            names,
            ["/dev/ttyUSB9", "/dev/ttyUSB10", "COM1", "COM2", "COM10"]
        );
        // listing never fails, even with no ports
        let _ = ports();
    }
}
