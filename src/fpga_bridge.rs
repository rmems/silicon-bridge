// SPDX-License-Identifier: MIT OR Apache-2.0
//! FPGA spike readback — blocking UART host adapter.
//!
//! Sends stimuli and reads spike state over a caller-selected serial port
//! using a dense Q8.8 layout. The default layout is SiliconBridge v3.0, an
//! **example** 16-channel profile with golden-byte evidence (Basys3 firmware
//! fixture). This module does not claim the crate only works with Basys3;
//! open any UART device explicitly and match firmware separately.
//!
//! Extracted from Eagle-Lander's Ship of Theseus neuromorphic core.
//!
//! ## Connecting
//!
//! Prefer an explicit port and [`SerialConfig`]. [`FpgaBridge::open_with_config`]
//! and [`FpgaBridge::builder`] accept any caller-selected path — Linux
//! `ttyUSB`/`ttyACM`, macOS `cu.*`, Windows `COM*`, `/dev/serial/by-id/...`,
//! or another device node — and do not filter that path.
//!
//! [`FpgaBridge::new`] remains as a **legacy** probe helper. It is not the
//! recommended public path: it guesses among USB-serial-looking names and, when
//! enumeration is empty or fails, the historical `/dev/ttyUSB0..2` list. A
//! port that opens is transport-open only; nothing here authenticates an FPGA.
//!
//! Opening a named port does not require serial enumeration. On Linux,
//! `serialport::available_ports` typically needs `libudev`; macOS and Windows
//! do not. Default-feature builds of this crate do not link `serialport` or
//! those system libraries.
//!
//! ## Timeouts
//!
//! [`SerialConfig::timeout`] is the `serialport` **per-I/O** timeout (each
//! `read` / `write`), not a whole-transaction deadline.
//! [`FpgaBridge::process_stimuli`] uses `read_exact`, which may issue several
//! reads to fill the reply; the call can therefore outlast the configured
//! timeout. A timeout after the request has been written does **not** rewind
//! FPGA state. This module does not silently retry or resend stimulus frames
//! — a retry would apply the stimulus again. After a failed I/O exchange the
//! handle requires [`FpgaBridge::recover`] before further stimuli.
//!
//! ## Q8.8 convention used here: signed
//!
//! Host stimuli and membrane potentials on the wire are **signed** Q8.8
//! (`i16`, two's complement, big-endian) encoded with
//! [`crate::encode_q88_signed`] — the **legacy UART clamp** of
//! [`crate::STIMULUS_Q88_MIN`]`..=`[`crate::STIMULUS_Q88_MAX`] (`±127.99`).
//! That helper is not the parameter-export contract: `.mem` images use
//! [`crate::encode_q88_signed_full`] over `[-128, 127.99609375]`, so `-128.0`
//! is `8003` on this wire and `8000` in a parameter file.
//!
//! | Aspect | This module (UART TX/RX) | `fpga_export` (`.mem`) |
//! |---|---|---|
//! | Encode with | [`crate::encode_q88_signed`] | [`crate::encode_q88_signed_full`] |
//! | Decode with | [`crate::q88_signed_to_f32`] | [`crate::q88_signed_to_f32`] |
//! | Raw type | `i16` (two's complement) | `i16` (two's complement) |
//! | Encoder input clamp | [`crate::STIMULUS_Q88_MIN`]`..=`[`crate::STIMULUS_Q88_MAX`] | [`crate::Q88_SIGNED_MIN`]`..=`[`crate::Q88_SIGNED_MAX`] |
//! | Byte order | raw binary, big-endian (MSB first) | ASCII hex, one `{:04X}` word per line |
//! | Use it for | host stimuli, RX membrane potentials | weights, thresholds, decay rates |
//!
//! [`crate::encode_q88_unsigned`] / [`crate::q88_to_f32`] are an
//! unsigned-magnitude pair and are **not** the hardware convention on either
//! path: a stimulus encoded with them turns every inhibitory input into `0`.
//!
//! ## Frames vs transport
//!
//! Request/response bytes are encoded by [`crate::DenseQ88Layout`] /
//! [`crate::encode_stimuli`] / [`crate::decode_response`] and do not depend
//! on this module. [`DenseQ88Layout::silicon_bridge_v3`] is the 16-channel
//! **example layout** with golden-byte evidence against Basys3 firmware.
//! Other dense sizes need matching FPGA firmware — changing the host layout
//! is not enough and does not reconfigure a board.
//!
//! A failed or partial exchange sets [`FpgaBridge::needs_recovery`]. Further
//! stimuli are refused until [`FpgaBridge::recover`]. This crate does not
//! resend frames automatically. The unframed v3 reply cannot detect every
//! stale same-length buffer; there is no checksum.

use crate::{
    AerRouteError, AerRouteTable, CodecError, DenseQ88Layout, RamDump, RamReadTarget,
    SILICON_BRIDGE_V3_RX_LEN, StimulusResponse, decode_ram_dump, decode_response,
    decode_response_v4, encode_ram_read, encode_request_v4, encode_route_table,
    encode_route_write_word, encode_stimuli, encode_stimuli_legacy_v3, ram_dump_frame_len,
    rx_frame_len_v4,
};
use serialport::{ClearBuffer, SerialPort, SerialPortInfo, SerialPortType};
use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;

/// Baud rate used by the SiliconBridge v3.0 example firmware layout.
pub const DEFAULT_BAUD_RATE: u32 = 115_200;

/// Default per-I/O timeout applied to the serial port.
///
/// This bounds a single `read` or `write`, not a whole
/// [`FpgaBridge::process_stimuli`] call — `read_exact` may issue several
/// reads, so the call can outlast this value.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_millis(100);

/// Linux device nodes probed when port enumeration yields nothing.
///
/// `serialport::available_ports` needs `libudev` on Linux and can come back
/// empty on a stripped-down host, so the original hard-coded probe list is
/// kept as a fallback for the legacy [`FpgaBridge::new`] helper rather than
/// removed.
const LEGACY_LINUX_PORTS: [&str; 3] = ["/dev/ttyUSB0", "/dev/ttyUSB1", "/dev/ttyUSB2"];

/// Validated baud rate and per-I/O timeout for opening a serial transport.
///
/// Construct with [`SerialConfig::new`] or [`SerialConfig::default`]. Fields
/// are private so a zero baud rate or a zero timeout cannot bypass validation.
/// A zero timeout is how `serialport` waits forever; this crate requires a
/// finite nonzero timeout.
///
/// ```rust
/// # #[cfg(feature = "uart")] {
/// use std::time::Duration;
/// use silicon_bridge::SerialConfig;
///
/// let cfg = SerialConfig::default();
/// assert_eq!(cfg.baud_rate(), silicon_bridge::DEFAULT_BAUD_RATE);
/// assert_eq!(cfg.timeout(), silicon_bridge::DEFAULT_IO_TIMEOUT);
/// assert!(SerialConfig::new(0, Duration::from_millis(100)).is_err());
/// assert!(SerialConfig::new(115_200, Duration::ZERO).is_err());
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialConfig {
    baud_rate: u32,
    timeout: Duration,
}

/// Why a [`SerialConfig`] was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SerialConfigError {
    /// Baud rate was `0`. `serialport` treats that as invalid input.
    ZeroBaudRate,
    /// Timeout was [`Duration::ZERO`]. In `serialport` that means "block
    /// forever", which is not a finite I/O timeout.
    ZeroTimeout,
}

impl fmt::Display for SerialConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroBaudRate => {
                write!(f, "serial baud rate must be nonzero")
            }
            Self::ZeroTimeout => write!(
                f,
                "serial I/O timeout must be nonzero; Duration::ZERO means wait forever"
            ),
        }
    }
}

impl std::error::Error for SerialConfigError {}

impl SerialConfig {
    /// Validate `baud_rate > 0` and a nonzero (hence finite) I/O timeout.
    pub fn new(baud_rate: u32, timeout: Duration) -> Result<Self, SerialConfigError> {
        if baud_rate == 0 {
            return Err(SerialConfigError::ZeroBaudRate);
        }
        if timeout.is_zero() {
            return Err(SerialConfigError::ZeroTimeout);
        }
        Ok(Self { baud_rate, timeout })
    }

    /// SiliconBridge v3.0 defaults: [`DEFAULT_BAUD_RATE`] and
    /// [`DEFAULT_IO_TIMEOUT`].
    pub fn defaults() -> Self {
        Self {
            baud_rate: DEFAULT_BAUD_RATE,
            timeout: DEFAULT_IO_TIMEOUT,
        }
    }

    /// Configured baud rate in bits per second.
    pub fn baud_rate(&self) -> u32 {
        self.baud_rate
    }

    /// Per-I/O timeout. Not a whole-transaction deadline.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Replace the baud rate, re-validating the pair.
    pub fn with_baud_rate(self, baud_rate: u32) -> Result<Self, SerialConfigError> {
        Self::new(baud_rate, self.timeout)
    }

    /// Replace the per-I/O timeout, re-validating the pair.
    pub fn with_timeout(self, timeout: Duration) -> Result<Self, SerialConfigError> {
        Self::new(self.baud_rate, timeout)
    }
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self::defaults()
    }
}

/// Serial-port setting that failed after the descriptor was already open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SerialConfigureOp {
    /// `SerialPort::set_baud_rate`.
    BaudRate,
    /// `SerialPort::set_timeout`.
    Timeout,
}

impl fmt::Display for SerialConfigureOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BaudRate => write!(f, "baud rate"),
            Self::Timeout => write!(f, "I/O timeout"),
        }
    }
}

/// Transport-layer failure when enumerating, opening, or configuring a port.
///
/// Framing and stimulus I/O use [`ExchangeError`] (`exchange` /
/// [`FpgaBridge::process_stimuli`]). These variants carry the port name and
/// operation so a caller can act without scraping stdout — this crate does not
/// print connection summaries.
#[derive(Debug)]
#[non_exhaustive]
pub enum SerialError {
    /// [`SerialConfig`] validation failed before any OS call.
    InvalidConfig(SerialConfigError),
    /// `serialport::available_ports` failed. Common on Linux without
    /// `libudev`. Opening a named path does not need this call.
    Enumerate {
        /// Underlying `serialport` error.
        source: serialport::Error,
    },
    /// The OS refused to open `port`.
    Open {
        /// Path or COM name that was requested.
        port: String,
        /// Underlying `serialport` error.
        source: serialport::Error,
    },
    /// An already-open port rejected a baud-rate or timeout change.
    Configure {
        /// Port name reported by the transport, or `"<unnamed>"`.
        port: String,
        /// Which setting was being applied.
        operation: SerialConfigureOp,
        /// Underlying `serialport` error.
        source: serialport::Error,
    },
    /// Legacy [`FpgaBridge::new`] tried every candidate and none opened.
    ProbeExhausted {
        /// Names that were attempted, in probe order.
        candidates: Vec<String>,
        /// Failure from the last candidate, when at least one open was tried.
        last_error: Option<Box<SerialError>>,
    },
}

impl fmt::Display for SerialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(err) => write!(f, "{err}"),
            Self::Enumerate { source } => {
                write!(f, "failed to enumerate serial ports: {source}")
            }
            Self::Open { port, source } => {
                write!(f, "failed to open serial port {port}: {source}")
            }
            Self::Configure {
                port,
                operation,
                source,
            } => write!(
                f,
                "failed to set {operation} on serial port {port}: {source}"
            ),
            Self::ProbeExhausted {
                candidates,
                last_error,
            } => {
                write!(
                    f,
                    "no serial port opened among {} candidate(s): {}",
                    candidates.len(),
                    candidates.join(", ")
                )?;
                if let Some(err) = last_error {
                    write!(f, " (last error: {err})")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for SerialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidConfig(err) => Some(err),
            Self::Enumerate { source } => Some(source),
            Self::Open { source, .. } => Some(source),
            Self::Configure { source, .. } => Some(source),
            Self::ProbeExhausted { last_error, .. } => last_error
                .as_deref()
                .map(|err| err as &(dyn std::error::Error + 'static)),
        }
    }
}

impl From<SerialConfigError> for SerialError {
    fn from(err: SerialConfigError) -> Self {
        Self::InvalidConfig(err)
    }
}

/// Map `serialport::available_ports` into [`SerialError::Enumerate`].
///
/// Extracted so tests can cover the error path without depending on `libudev`.
fn ports_from_available(
    result: Result<Vec<SerialPortInfo>, serialport::Error>,
) -> Result<Vec<SerialPortInfo>, SerialError> {
    result.map_err(|source| SerialError::Enumerate { source })
}

/// Filter already-enumerated ports to USB-serial-looking names.
///
/// This is a **selection heuristic**, not FPGA authentication. It does not
/// open ports or send stimuli.
fn select_usb_serial_ports(ports: Vec<SerialPortInfo>) -> Vec<SerialPortInfo> {
    ports
        .into_iter()
        .filter(|p| is_fpga_port_name(&p.port_name))
        .collect()
}

/// Fluent constructor for a named port plus baud rate and timeout.
///
/// The path is not filtered: any platform-native or custom identifier is
/// passed to `serialport`. Validation of baud rate and timeout happens in
/// [`FpgaBridgeBuilder::open`].
///
/// ```no_run
/// # #[cfg(feature = "uart")]
/// # fn example() -> Result<(), silicon_bridge::SerialError> {
/// use std::time::Duration;
/// use silicon_bridge::FpgaBridge;
///
/// let _bridge = FpgaBridge::builder("/dev/ttyACM0")
///     .baud_rate(115_200)
///     .timeout(Duration::from_millis(100))
///     .open()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct FpgaBridgeBuilder {
    port_name: String,
    baud_rate: u32,
    timeout: Duration,
}

impl FpgaBridgeBuilder {
    /// Start a builder for `port_name` with SiliconBridge v3.0 defaults.
    pub fn new(port_name: impl Into<String>) -> Self {
        Self {
            port_name: port_name.into(),
            baud_rate: DEFAULT_BAUD_RATE,
            timeout: DEFAULT_IO_TIMEOUT,
        }
    }

    /// Set the requested baud rate. Validated when [`Self::open`] is called.
    #[must_use]
    pub fn baud_rate(mut self, baud_rate: u32) -> Self {
        self.baud_rate = baud_rate;
        self
    }

    /// Set the per-I/O timeout. Validated when [`Self::open`] is called.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replace baud rate and timeout from an already-validated config.
    #[must_use]
    pub fn config(mut self, config: SerialConfig) -> Self {
        self.baud_rate = config.baud_rate();
        self.timeout = config.timeout();
        self
    }

    /// Open the port. Does not send stimulus frames or print to stdout.
    pub fn open(self) -> Result<FpgaBridge, SerialError> {
        let config = SerialConfig::new(self.baud_rate, self.timeout)?;
        FpgaBridge::open_with_config(&self.port_name, config)
    }
}

/// A blocking UART connection using a dense Q8.8 host layout (SiliconBridge
/// v3.0 by default).
///
/// Construction opens a serial transport only. [`Self::is_transport_open`]
/// reports that the OS accepted the port. Nothing in this crate verifies that
/// the peer is FPGA firmware or that it speaks SiliconBridge. Basys3 is the
/// golden-byte example board, not a runtime requirement.
///
/// Framing lives in [`crate::DenseQ88Layout`]. This type owns the serial
/// descriptor, recovery latch, and I/O.
pub struct FpgaBridge {
    port: Box<dyn SerialPort>,
    /// `true` after a successful open or [`Self::from_port`]. Not protocol
    /// identity.
    transport_open: bool,
    /// Latch used by [`Self::ping`]. Starts `true` (transport open, not
    /// verified). A failed ping sets it `false`; [`Self::recover`] restores it
    /// after clearing the transport. This is not device identity.
    active: bool,
    /// Set when a write/read fails mid-exchange. Further stimuli are refused
    /// until [`Self::recover`].
    needs_recovery: bool,
    /// Explicit caller assertion that the peer runs matching UART v4
    /// firmware. Defaults to `false`; see [`Self::enable_uart_v4`].
    uart_v4_enabled: bool,
}

impl fmt::Debug for FpgaBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FpgaBridge")
            .field("port", &self.port.name())
            .field("transport_open", &self.transport_open)
            .field("active", &self.active)
            .field("needs_recovery", &self.needs_recovery)
            .field("uart_v4_enabled", &self.uart_v4_enabled)
            .finish()
    }
}

/// Failure during a stimulus exchange on an already-open port.
///
/// Codec failures happen before any write. A failed or partial I/O
/// transaction sets [`FpgaBridge::needs_recovery`]; the next exchange is
/// refused until [`FpgaBridge::recover`]. This crate does not resend the
/// stimulus frame automatically.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExchangeError {
    /// [`FpgaBridge::is_active`] is false after a failed `ping`; call
    /// [`FpgaBridge::recover`] before another exchange.
    NotActive,
    /// A previous exchange failed part-way; call [`FpgaBridge::recover`].
    NeedsRecovery,
    /// A UART v4 exchange was requested without [`FpgaBridge::enable_uart_v4`].
    /// Nothing was written.
    UartV4NotEnabled,
    /// Encode or decode failed. No bytes were written when this comes from
    /// [`encode_stimuli`].
    Codec(CodecError),
    /// A route-write frame failed `aer-route-v1` validation. Returned by
    /// [`FpgaBridge::write_route_entry`] / [`FpgaBridge::write_route_table`]
    /// before any byte is written.
    InvalidRoute(AerRouteError),
    /// Writing or flushing the request failed. The peer may have seen a
    /// prefix; the stimulus is not retried.
    Write {
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Reading the reply failed after the request was written. The peer has
    /// already consumed the stimulus.
    Read {
        /// Underlying I/O error.
        source: io::Error,
    },
    /// [`FpgaBridge::recover`] could not clear the port buffers.
    Recover {
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotActive => write!(f, "FPGA bridge is not active"),
            Self::NeedsRecovery => write!(
                f,
                "previous UART exchange failed; call recover() before further stimuli"
            ),
            Self::UartV4NotEnabled => write!(
                f,
                "UART v4 exchange refused: call enable_uart_v4() only for matching v4 firmware"
            ),
            Self::Codec(err) => write!(f, "{err}"),
            Self::InvalidRoute(err) => write!(f, "{err}"),
            Self::Write { source } => write!(f, "failed to write frame: {source}"),
            Self::Read { source } => write!(f, "failed to read stimulus reply: {source}"),
            Self::Recover { source } => write!(f, "failed to recover serial buffers: {source}"),
        }
    }
}

impl std::error::Error for ExchangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Codec(err) => Some(err),
            Self::InvalidRoute(err) => Some(err),
            Self::Write { source } | Self::Read { source } | Self::Recover { source } => {
                Some(source)
            }
            Self::NotActive | Self::NeedsRecovery | Self::UartV4NotEnabled => None,
        }
    }
}

impl From<CodecError> for ExchangeError {
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl From<AerRouteError> for ExchangeError {
    fn from(err: AerRouteError) -> Self {
        Self::InvalidRoute(err)
    }
}

/// Report whether `port_name` looks like a USB serial adapter an FPGA dev
/// board would appear as.
///
/// The Basys3 exposes an FTDI bridge, but the device name depends entirely on
/// the host OS, so matching only `ttyUSB` made [`find_fpga_ports`] return an
/// empty list on every non-Linux machine:
///
/// | OS | Example name | Matched by |
/// |---|---|---|
/// | Linux (FTDI, CP210x) | `/dev/ttyUSB0` | `ttyUSB` prefix |
/// | Linux (CDC-ACM) | `/dev/ttyACM0` | `ttyACM` prefix |
/// | macOS | `/dev/cu.usbserial-210319B` | `cu.usb` / `tty.usb` prefix |
/// | Windows | `COM3` | `COM` + digits |
///
/// Any directory prefix is stripped first, so a bare name and a full device
/// path classify identically.
///
/// This is a **name heuristic for optional filtering**, not authentication.
/// [`FpgaBridge::open_with_config`] does not consult this predicate, so a
/// caller may open `cu.*` (including non-`usb` call-out nodes), `COM*`, or a
/// custom path such as `/dev/serial/by-id/...`.
///
/// ```rust
/// # #[cfg(feature = "uart")] {
/// use silicon_bridge::is_fpga_port_name;
///
/// assert!(is_fpga_port_name("/dev/ttyUSB0"));
/// assert!(is_fpga_port_name("/dev/cu.usbserial-210319B"));
/// assert!(is_fpga_port_name("COM3"));
/// assert!(!is_fpga_port_name("/dev/ttyS0")); // on-board 16550, not USB
/// # }
/// ```
pub fn is_fpga_port_name(port_name: &str) -> bool {
    // `available_ports` reports "/dev/ttyUSB0" on Unix but a bare "COM3" on
    // Windows, so compare on the final path component either way.
    let name = port_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(port_name)
        .trim();

    // Linux: FTDI / CP210x bridges, then CDC-ACM boards.
    if name.starts_with("ttyUSB") || name.starts_with("ttyACM") {
        return true;
    }

    // macOS: call-out and dial-in nodes for the same USB device.
    if name.starts_with("cu.usb") || name.starts_with("tty.usb") {
        return true;
    }

    // Windows: COM followed by at least one digit, so a stray "COMPUTER"
    // style name is not treated as a port.
    match name.strip_prefix("COM") {
        Some(index) => !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Build the ordered probe list [`FpgaBridge::new`] walks.
///
/// Enumerated ports come first, in the order the OS reported them. The
/// [`LEGACY_LINUX_PORTS`] fallback is appended only when enumeration produced
/// nothing, so a host that can enumerate is never slowed down by opening
/// Linux device nodes that cannot exist on it.
fn candidate_ports(discovered: Vec<String>) -> Vec<String> {
    if discovered.is_empty() {
        return LEGACY_LINUX_PORTS
            .iter()
            .map(|p| (*p).to_string())
            .collect();
    }
    discovered
}

/// USB vendor id of FTDI, whose FT2232H is the Basys3's USB-UART bridge.
const VID_FTDI: u16 = 0x0403;

/// Digilent's own USB vendor id, used by some of their boards.
const VID_DIGILENT: u16 = 0x1443;

/// Probe-order preference for a serial port, lowest first.
///
/// This is a *preference*, not identification — a serial port cannot be
/// identified as an FPGA without writing to it. It only means that when several
/// adapters are attached, the one whose vendor id matches the Basys3's bridge
/// is tried before a generic USB-serial cable or an unclassified device.
fn usb_rank(vid: Option<u16>) -> u8 {
    match vid {
        Some(VID_FTDI | VID_DIGILENT) => 0,
        Some(_) => 1,
        None => 2,
    }
}

/// Extract the USB vendor id from a port, when the OS reported one.
fn port_vid(info: &SerialPortInfo) -> Option<u16> {
    match &info.port_type {
        SerialPortType::UsbPort(usb) => Some(usb.vid),
        _ => None,
    }
}

impl FpgaBridge {
    /// Open the first USB-serial-looking port that accepts a connection.
    ///
    /// **Legacy convenience.** Prefer [`Self::open_with_config`] or
    /// [`Self::builder`] when the device path is known. This method is kept so
    /// existing callers do not have to migrate immediately; it is not the
    /// recommended public path.
    ///
    /// Ports are discovered with [`find_fpga_ports`]. When enumeration returns
    /// nothing or fails (for example `libudev` is unavailable), the historical
    /// Linux probe list (`/dev/ttyUSB0`, `/dev/ttyUSB1`, `/dev/ttyUSB2`) is
    /// tried instead. Defaults are [`DEFAULT_BAUD_RATE`] and
    /// [`DEFAULT_IO_TIMEOUT`].
    ///
    /// This method does not print to stdout. Connection summaries are the
    /// caller's responsibility (`port_name` is in [`SerialError`] on failure).
    ///
    /// # This does not verify the peer
    ///
    /// A port that opens is assumed to be the board. Nothing handshakes
    /// first, and not for lack of trying: an earlier revision of this method
    /// called [`ping`](Self::ping) on every candidate before accepting it,
    /// but review caught two problems the SiliconBridge v3.0 wire protocol
    /// makes unavoidable without a firmware change. `ping` calls
    /// [`process_stimuli`](Self::process_stimuli), which is a real stimulus
    /// frame — the "probe" advances the FPGA's membrane/spike state exactly
    /// as a genuine experiment step would, so construction itself would have
    /// a side effect. And the protocol carries no marker that identifies the
    /// far end: a 36-byte reply from *any* serial device reads as a valid
    /// response, so the "handshake" would accept a coincidentally
    /// same-sized-reply peer just as readily as it now accepts a
    /// same-opens-fine one. Confirming the peer for real needs a dedicated,
    /// side-effect-free handshake command in the firmware protocol, which is
    /// out of scope for this crate.
    ///
    /// Two things narrow the risk today. Candidates are ordered by USB
    /// vendor id, so a port from FTDI or Digilent — the Basys3's bridge — is
    /// tried before a generic adapter or an unclassified device. And
    /// [`FpgaBridge::open_with_config`] takes a port name, so a caller that
    /// knows which device it wants never has to guess — [`list_serial_ports`]
    /// returns the full [`SerialPortInfo`], serial number included, to pick
    /// from.
    pub fn new() -> Result<Self, SerialError> {
        let discovered = match find_fpga_ports() {
            Ok(mut found) => {
                // Stable sort: within one rank the OS's own ordering is preserved.
                found.sort_by_key(|info| usb_rank(port_vid(info)));
                found.into_iter().map(|info| info.port_name).collect()
            }
            // Enumeration failure is not fatal for this legacy helper: fall
            // back to the historical Linux probe list, same as an empty result.
            Err(_) => Vec::new(),
        };

        let candidates = candidate_ports(discovered);
        let mut last_error = None;

        for port_name in &candidates {
            match Self::open(port_name) {
                Ok(bridge) => return Ok(bridge),
                Err(err) => last_error = Some(err),
            }
        }

        Err(SerialError::ProbeExhausted {
            candidates,
            last_error: last_error.map(Box::new),
        })
    }

    /// Start a builder for an explicit port identifier.
    ///
    /// The name is not required to pass [`is_fpga_port_name`].
    pub fn builder(port_name: impl Into<String>) -> FpgaBridgeBuilder {
        FpgaBridgeBuilder::new(port_name)
    }

    /// Open a named serial port at the SiliconBridge v3.0 defaults.
    ///
    /// Prefer [`Self::open_with_config`] when baud rate or timeout must differ
    /// from [`SerialConfig::default`]. Prefer this over [`FpgaBridge::new`]
    /// whenever the board's port is known — `COM4` on Windows,
    /// `/dev/cu.usbserial-210319B` on macOS, or a stable
    /// `/dev/serial/by-id/...` symlink on Linux. Discovery cannot tell two
    /// identical FTDI adapters apart; a name can.
    ///
    /// Does not send stimulus frames.
    pub fn open(port_name: &str) -> Result<Self, SerialError> {
        Self::open_with_config(port_name, SerialConfig::default())
    }

    /// Open `port_name` with an explicit baud rate and per-I/O timeout.
    ///
    /// `port_name` is passed to `serialport` as-is. It is **not** filtered
    /// through [`is_fpga_port_name`], so Linux `ttyUSB`/`ttyACM`, macOS `cu.*`,
    /// Windows `COM*`, and caller-selected custom paths are all accepted.
    ///
    /// Does not send stimulus frames. A successful return means the OS opened
    /// the descriptor ([`Self::is_transport_open`]); it does not mean the peer
    /// answered SiliconBridge.
    pub fn open_with_config(port_name: &str, config: SerialConfig) -> Result<Self, SerialError> {
        let port = serialport::new(port_name, config.baud_rate())
            .timeout(config.timeout())
            .open()
            .map_err(|source| SerialError::Open {
                port: port_name.to_string(),
                source,
            })?;
        Ok(Self {
            port,
            transport_open: true,
            active: true,
            needs_recovery: false,
            uart_v4_enabled: false,
        })
    }

    /// Wrap an already-open serial transport.
    ///
    /// Use this in tests (and hosts that opened the port themselves) so
    /// configuration, error, and scripted Read/Write exchange paths can run
    /// without a physical board.
    ///
    /// The handle is marked transport-open only. This does not send frames or
    /// verify SiliconBridge identity.
    pub fn from_port(port: Box<dyn SerialPort>) -> Self {
        Self {
            port,
            transport_open: true,
            active: true,
            needs_recovery: false,
            uart_v4_enabled: false,
        }
    }

    /// Apply `config` to an already-open port, then wrap it.
    ///
    /// Fails with [`SerialError::Configure`] if the transport rejects the baud
    /// rate or timeout. Does not send stimulus frames.
    pub fn from_port_with_config(
        mut port: Box<dyn SerialPort>,
        config: SerialConfig,
    ) -> Result<Self, SerialError> {
        let port_name = port.name().unwrap_or_else(|| "<unnamed>".to_string());
        port.set_baud_rate(config.baud_rate())
            .map_err(|source| SerialError::Configure {
                port: port_name.clone(),
                operation: SerialConfigureOp::BaudRate,
                source,
            })?;
        port.set_timeout(config.timeout())
            .map_err(|source| SerialError::Configure {
                port: port_name,
                operation: SerialConfigureOp::Timeout,
                source,
            })?;
        Ok(Self {
            port,
            transport_open: true,
            active: true,
            needs_recovery: false,
            uart_v4_enabled: false,
        })
    }

    /// Legacy v3 exchange: pad/truncate to 16 channels and return potentials
    /// and spikes (switch state discarded).
    ///
    /// Encoding is [`encode_stimuli_legacy_v3`]. Prefer [`Self::exchange`]
    /// with [`DenseQ88Layout::silicon_bridge_v3`] for an exact finite vector
    /// and a structured [`StimulusResponse`] (including switches). A non-v3
    /// layout needs matching FPGA firmware.
    ///
    /// The port timeout is per `read`/`write`, not a whole-call deadline.
    /// Extra `read_exact` syscalls are not a retransmission. After I/O
    /// failure the handle requires [`Self::recover`]. The unframed v3 RX
    /// format cannot reliably detect a stale same-length reply.
    pub fn process_stimuli(
        &mut self,
        stimuli: &[f32],
    ) -> Result<(Vec<f32>, Vec<bool>), ExchangeError> {
        let response = self.exchange_legacy(stimuli)?;
        Ok((response.potentials, response.spikes))
    }

    /// Legacy v3 exchange returning the full structured reply.
    ///
    /// Pads/truncates like [`encode_stimuli_legacy_v3`].
    pub fn exchange_legacy(&mut self, stimuli: &[f32]) -> Result<StimulusResponse, ExchangeError> {
        self.ensure_ready()?;
        let tx = encode_stimuli_legacy_v3(stimuli);
        self.write_frame(&tx)?;
        let rx = self.read_frame(SILICON_BRIDGE_V3_RX_LEN)?;
        decode_response(&DenseQ88Layout::silicon_bridge_v3(), &rx).map_err(ExchangeError::from)
    }

    /// Checked exchange for an explicit layout.
    ///
    /// `stimuli` must have exactly `layout.input_channels()` finite values or
    /// this returns [`ExchangeError::Codec`] **before** any write.
    pub fn exchange(
        &mut self,
        layout: &DenseQ88Layout,
        stimuli: &[f32],
    ) -> Result<StimulusResponse, ExchangeError> {
        self.exchange_captured(layout, stimuli)
            .map(|(_, reply)| reply)
    }

    /// As [`Self::exchange`], retaining both actual wire frames from the same
    /// transaction. A successful fixed-length read does not prove alignment.
    pub fn exchange_captured(
        &mut self,
        layout: &DenseQ88Layout,
        stimuli: &[f32],
    ) -> Result<(crate::experiment::Frames, StimulusResponse), ExchangeError> {
        self.ensure_ready()?;
        let tx = encode_stimuli(layout, stimuli)?;
        self.exchange_frames(layout, tx)
    }

    /// Send an exact 16-word HDL fixture, including words outside the
    /// floating-point stimulus clamp. Does not issue reset or step commands.
    pub fn exchange_words_v3(
        &mut self,
        words: &[i16; 16],
    ) -> Result<(crate::experiment::Frames, StimulusResponse), ExchangeError> {
        self.ensure_ready()?;
        let mut tx = vec![crate::DENSE_Q88_SYNC];
        tx.extend(words.iter().flat_map(|word| word.to_be_bytes()));
        self.exchange_frames(&DenseQ88Layout::silicon_bridge_v3(), tx)
    }

    fn exchange_frames(
        &mut self,
        layout: &DenseQ88Layout,
        tx: Vec<u8>,
    ) -> Result<(crate::experiment::Frames, StimulusResponse), ExchangeError> {
        let rx_len = layout.rx_len()?;
        self.write_frame(&tx)?;
        let rx = self.read_frame(rx_len)?;
        let reply = decode_response(layout, &rx)?;
        Ok((
            crate::experiment::Frames {
                request: tx,
                response: rx,
            },
            reply,
        ))
    }

    /// Opt in to [`Self::exchange_v4`].
    ///
    /// Calling this asserts that the peer runs a separately pinned
    /// `silicon-hdl` build that speaks UART v4 (`docs/uart-v4-protocol.md`).
    /// The crate cannot verify that. **Current Basys 3 SiliconBridge v3.0
    /// firmware does not understand v4**; do not enable it for that board.
    /// The default v3 paths ([`Self::exchange`], [`Self::exchange_legacy`],
    /// [`Self::process_stimuli`], [`Self::ping`]) are unchanged and keep
    /// sending v3 frames regardless of this flag.
    pub fn enable_uart_v4(&mut self) {
        self.uart_v4_enabled = true;
    }

    /// Revoke the [`Self::enable_uart_v4`] opt-in.
    pub fn disable_uart_v4(&mut self) {
        self.uart_v4_enabled = false;
    }

    /// Whether [`Self::exchange_v4`] is permitted on this handle.
    pub fn is_uart_v4_enabled(&self) -> bool {
        self.uart_v4_enabled
    }

    /// Opt-in UART v4 exchange: a CRC-protected request carrying
    /// `request_id`, and a reply that must echo that id.
    ///
    /// Refused with [`ExchangeError::UartV4NotEnabled`] (no write) unless
    /// [`Self::enable_uart_v4`] was called. Encode failures (wrong length,
    /// non-finite input) also occur before any write. The request is never
    /// resent. A reply with a bad CRC, id, version, or length returns
    /// [`ExchangeError::Codec`]; the handle is then latched for
    /// [`Self::recover`] because the byte stream may be out of sync.
    pub fn exchange_v4(
        &mut self,
        layout: &DenseQ88Layout,
        request_id: u32,
        stimuli: &[f32],
    ) -> Result<StimulusResponse, ExchangeError> {
        self.ensure_ready()?;
        if !self.uart_v4_enabled {
            return Err(ExchangeError::UartV4NotEnabled);
        }
        let tx = encode_request_v4(layout, request_id, stimuli)?;
        let rx_len = rx_frame_len_v4(layout)?;
        self.write_frame(&tx)?;
        let rx = self.read_frame(rx_len)?;
        decode_response_v4(layout, request_id, &rx).map_err(|err| {
            self.needs_recovery = true;
            ExchangeError::from(err)
        })
    }

    /// Write one `aer-route-v1` table entry: a five-byte `0xA5` target-3
    /// frame `[0xA5, 0x03, address, data_hi, data_lo]`.
    ///
    /// Contract facts (silicon-hdl `SocProtocolFsm.sv`, pinned revision
    /// `bcdf630c01016ea0ba4d4637af4911b81e30a592`): target 3 selects the route
    /// table, only the low four address bits are used, an entry with
    /// reserved bits set is rejected and pulses `route_fault`, writes during
    /// an in-flight lookup are rejected, and **no acknowledgement byte is
    /// returned** — this method never reads.
    ///
    /// Validation happens before any write: an out-of-range address or a
    /// word with reserved bits set returns [`ExchangeError::InvalidRoute`]
    /// without touching the port. I/O failures keep [`ExchangeError::Write`]
    /// semantics and latch [`Self::needs_recovery`]; the frame is not resent.
    pub fn write_route_entry(&mut self, address: u8, word: u16) -> Result<(), ExchangeError> {
        self.ensure_ready()?;
        let frame = encode_route_write_word(address, word)?;
        self.write_frame(&frame)
    }

    /// Write all 16 entries of `table`, in ascending address order, as 16
    /// target-3 frames. [`ExchangeError::InvalidRoute`] is returned before
    /// any byte is written when `table` fails
    /// [`AerRouteTable::validate`] — `OverBudget` or `DanglingRoute` — or
    /// when its words carry reserved bits.
    ///
    /// Same no-acknowledgement contract as [`Self::write_route_entry`]. The
    /// HDL drops a write that overlaps an in-flight lookup without any
    /// signal back, so quiesce event traffic before writing. A
    /// mid-sequence I/O failure leaves a partially-written table on the
    /// FPGA; the crate does not resend and latches [`Self::needs_recovery`].
    pub fn write_route_table(&mut self, table: &AerRouteTable) -> Result<(), ExchangeError> {
        self.ensure_ready()?;
        for frame in encode_route_table(table)? {
            self.write_frame(&frame)?;
        }
        Ok(())
    }

    /// Read `word_count` consecutive Q8.8 words from a runtime RAM bank: a
    /// five-byte `0xA6` request `[0xA6, target, address, len_hi, len_lo]`,
    /// answered by a dump frame of `5 + 2 * word_count` bytes — the echoed
    /// request as a header, then the words big-endian (silicon-hdl #113).
    ///
    /// Contract facts (`SocProtocolFsm.sv`):
    ///
    /// - Readable targets are [`RamReadTarget::Weight`],
    ///   [`RamReadTarget::Threshold`], and [`RamReadTarget::Leak`]. The AER
    ///   route table has no config read port and cannot be selected.
    /// - The read borrows each RAM's single port for one fabric cycle under
    ///   the same gating as a `0xA5` write (LIF sweep, STDP writeback, and
    ///   routing all idle). A dump that spans a 1 ms tick may stall
    ///   mid-frame — `read_exact` still completes — but it is **not an
    ///   atomic snapshot**: a bank the fabric keeps writing (STDP weights
    ///   with SW14 high) can return words straddling a writeback. Quiesce
    ///   learning or dump after the session for parity/re-flash fidelity.
    /// - Dumps share the TX serializer with stimulus responses. A response
    ///   already in flight when the request lands streams **first**, so the
    ///   echoed header is the only synchronization marker: a mismatch means
    ///   the byte stream is desynchronized, not a partial dump. Finish any
    ///   in-flight [`Self::exchange`] before reading.
    /// - `word_count == 0` is rejected before any write — the RTL consumes
    ///   it silently and the ensuing `read_exact` would hit the port
    ///   timeout instead.
    ///
    /// Validation happens before any write. I/O failures keep
    /// [`ExchangeError::Write`] / [`ExchangeError::Read`] semantics and
    /// latch [`Self::needs_recovery`]; the request is not resent. An echo
    /// mismatch returns [`ExchangeError::Codec`] and latches recovery —
    /// like a v4 integrity failure, the stream may be out of sync.
    pub fn read_ram_words(
        &mut self,
        target: RamReadTarget,
        start_address: u8,
        word_count: u16,
    ) -> Result<RamDump, ExchangeError> {
        self.ensure_ready()?;
        let tx = encode_ram_read(target, start_address, word_count)?;
        self.write_frame(&tx)?;
        let rx = self.read_frame(ram_dump_frame_len(word_count))?;
        decode_ram_dump(target, start_address, word_count, &rx).map_err(|err| {
            self.needs_recovery = true;
            ExchangeError::from(err)
        })
    }

    fn ensure_ready(&self) -> Result<(), ExchangeError> {
        if !self.active {
            return Err(ExchangeError::NotActive);
        }
        if self.needs_recovery {
            return Err(ExchangeError::NeedsRecovery);
        }
        Ok(())
    }

    fn write_frame(&mut self, tx: &[u8]) -> Result<(), ExchangeError> {
        if let Err(source) = self.port.write_all(tx).and_then(|()| self.port.flush()) {
            self.needs_recovery = true;
            return Err(ExchangeError::Write { source });
        }
        Ok(())
    }

    fn read_frame(&mut self, len: usize) -> Result<Vec<u8>, ExchangeError> {
        let mut rx = vec![0u8; len];
        if let Err(source) = self.port.read_exact(&mut rx) {
            self.needs_recovery = true;
            return Err(ExchangeError::Read { source });
        }
        Ok(rx)
    }

    /// Clear serial buffers after a failed exchange so the next call does
    /// not consume leftover bytes as a fresh reply.
    ///
    /// Required after [`ExchangeError::Write`] or [`ExchangeError::Read`],
    /// including either error observed through [`Self::ping`]. A successful
    /// recovery also clears the inactive ping latch so the handle can exchange
    /// again without being reconstructed.
    /// Clearing the host buffers cannot detect a stale same-length reply
    /// already sitting in the FPGA UART, and it does not resynchronize the
    /// FPGA command receiver: after a failed write that may have delivered
    /// only a partial frame (for example a truncated `0xA5` route write),
    /// the receiver FSM keeps consuming the next bytes as that frame's
    /// payload until its inter-byte idle timeout expires
    /// (`SocProtocolFsm.sv`, silicon-hdl pin `bcdf630c…`). Wait out that
    /// idle interval — or reset the FPGA — before issuing further
    /// commands; [`Self::recover`] only clears host-side state.
    pub fn recover(&mut self) -> Result<(), ExchangeError> {
        self.port
            .clear(ClearBuffer::All)
            .map_err(|source| ExchangeError::Recover {
                source: io::Error::from(source),
            })?;
        self.needs_recovery = false;
        self.active = true;
        Ok(())
    }

    /// Whether the next exchange is blocked pending [`Self::recover`].
    pub fn needs_recovery(&self) -> bool {
        self.needs_recovery
    }

    /// Send a real 16-channel stimulus of `0.1` and treat any reply as success.
    ///
    /// **This is not a passive discovery ping.** It calls
    /// [`process_stimuli`](Self::process_stimuli) with nonzero values, so a
    /// successful call advances membrane/spike state on the far end exactly
    /// as an experiment step would. It does not identify the peer as FPGA
    /// firmware: any 36-byte reply parses as valid. On error the handle is
    /// latched inactive ([`Self::is_active`] becomes `false`) even though the
    /// serial descriptor remains open ([`Self::is_transport_open`]). Call
    /// [`Self::recover`] to clear the transport and make exchanges eligible
    /// again; recovery does not resend the failed stimulus.
    ///
    /// Do not use this to decide which enumerated port is "the board".
    pub fn ping(&mut self) -> bool {
        let test_stimuli = [0.1; 16];
        match self.process_stimuli(&test_stimuli) {
            Ok(_) => true,
            Err(_) => {
                self.active = false;
                false
            }
        }
    }

    /// Whether exchanges are eligible under the [`Self::ping`] activity latch.
    ///
    /// Starts `true` after open, becomes `false` after a failed ping, and is
    /// restored by successful [`Self::recover`]. This is **not** verified
    /// protocol responsiveness and is **not** FPGA identity. Prefer
    /// [`Self::is_transport_open`] for "did the OS accept the port?".
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether this handle holds an opened serial transport.
    ///
    /// Distinct from [`Self::is_active`] (the ping latch) and from any claim
    /// that the peer speaks SiliconBridge.
    pub fn is_transport_open(&self) -> bool {
        self.transport_open
    }
}

/// Enumerate every serial port the OS reports.
///
/// This does **not** open ports, send stimuli, or claim that any device is an
/// FPGA. USB metadata on [`SerialPortInfo`] can help a caller choose a port;
/// that is selection assistance, not authentication.
///
/// On Linux this typically requires `libudev`. A missing library or other
/// enumerator failure is [`SerialError::Enumerate`], not an empty `Vec`.
/// Opening a caller-selected path via [`FpgaBridge::open_with_config`] does
/// not call this function.
pub fn list_serial_ports() -> Result<Vec<SerialPortInfo>, SerialError> {
    ports_from_available(serialport::available_ports())
}

/// Enumerate serial ports whose names look like a USB-serial FPGA adapter.
///
/// Matching is delegated to [`is_fpga_port_name`], so macOS `cu.usb*` nodes
/// and Windows `COM*` ports are returned alongside Linux `ttyUSB` / `ttyACM`
/// devices. This is a name heuristic, not a claim that every returned port is
/// an FPGA. Enumeration errors are returned rather than converted into an
/// empty list — use [`list_serial_ports`] when you need every OS-reported
/// device, including names this filter would drop.
///
/// Does not open ports or send stimuli.
pub fn find_fpga_ports() -> Result<Vec<SerialPortInfo>, SerialError> {
    Ok(select_usb_serial_ports(list_serial_ports()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serialport::{ClearBuffer, DataBits, FlowControl, Parity, StopBits, UsbPortInfo};
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};

    #[test]
    fn linux_usb_serial_nodes_are_fpga_ports() {
        assert!(is_fpga_port_name("/dev/ttyUSB0"));
        assert!(is_fpga_port_name("/dev/ttyUSB11"));
        assert!(is_fpga_port_name("ttyUSB0"));
        assert!(is_fpga_port_name("/dev/ttyACM0"));
    }

    #[test]
    fn macos_usb_serial_nodes_are_fpga_ports() {
        assert!(is_fpga_port_name("/dev/cu.usbserial-210319B"));
        assert!(is_fpga_port_name("/dev/tty.usbserial-210319B"));
        assert!(is_fpga_port_name("/dev/cu.usbmodem14201"));
    }

    #[test]
    fn windows_com_ports_are_fpga_ports() {
        assert!(is_fpga_port_name("COM1"));
        assert!(is_fpga_port_name("COM12"));
        assert!(is_fpga_port_name(r"\\.\COM3"));
    }

    /// The old `contains("ttyUSB")` filter returned nothing on macOS and
    /// Windows, which is the bug this predicate exists to fix.
    #[test]
    fn non_linux_names_were_missed_by_a_ttyusb_substring_filter() {
        for name in ["/dev/cu.usbserial-210319B", "COM3", "/dev/ttyACM0"] {
            assert!(
                !name.contains("ttyUSB"),
                "{name} would need the new matcher"
            );
            assert!(is_fpga_port_name(name), "{name} should be an FPGA port");
        }
    }

    #[test]
    fn non_usb_serial_devices_are_rejected() {
        assert!(!is_fpga_port_name("/dev/ttyS0")); // on-board 16550 UART
        assert!(!is_fpga_port_name("/dev/ttyprintk"));
        assert!(!is_fpga_port_name("/dev/null"));
        assert!(!is_fpga_port_name("COM")); // no index
        assert!(!is_fpga_port_name("COMPUTER")); // not a port index
        assert!(!is_fpga_port_name(""));
    }

    /// A `ttyUSB` substring anywhere in a path used to be enough; matching now
    /// happens on the final path component only.
    #[test]
    fn matching_uses_the_final_path_component() {
        assert!(!is_fpga_port_name("/dev/ttyUSB-shaped-dir/ttyS0"));
        assert!(is_fpga_port_name("/some/odd/dir/ttyUSB0"));
    }

    #[test]
    fn discovered_ports_are_probed_in_order_without_the_legacy_list() {
        let discovered = vec!["COM7".to_string(), "COM3".to_string()];
        assert_eq!(candidate_ports(discovered.clone()), discovered);
    }

    /// `new` cannot confirm an FPGA without writing protocol bytes to whatever
    /// answered, so it prefers the Basys3's own bridge vendor instead.
    #[test]
    fn basys3_bridge_vendors_are_probed_before_generic_adapters() {
        assert_eq!(usb_rank(Some(VID_FTDI)), 0);
        assert_eq!(usb_rank(Some(VID_DIGILENT)), 0);
        assert_eq!(
            usb_rank(Some(0x10C4)),
            1,
            "CP210x: plausible, not preferred"
        );
        assert_eq!(usb_rank(None), 2, "no USB descriptor at all");

        assert!(usb_rank(Some(VID_FTDI)) < usb_rank(Some(0x10C4)));
        assert!(usb_rank(Some(0x10C4)) < usb_rank(None));
    }

    /// Ranking must be a total order over the three tiers, so `sort_by_key`
    /// gives a deterministic probe order.
    #[test]
    fn ranking_orders_a_mixed_bus_deterministically() {
        let mut ranks: Vec<u8> = [None, Some(0x10C4), Some(VID_FTDI), Some(0x1A86)]
            .into_iter()
            .map(usb_rank)
            .collect();
        ranks.sort_unstable();
        assert_eq!(ranks, [0, 1, 1, 2]);
    }

    /// When enumeration comes back empty the historical Linux probe list is
    /// still tried, so hosts without `libudev` behave as they did before.
    #[test]
    fn empty_discovery_falls_back_to_the_legacy_linux_ports() {
        assert_eq!(
            candidate_ports(Vec::new()),
            vec!["/dev/ttyUSB0", "/dev/ttyUSB1", "/dev/ttyUSB2"]
        );
    }

    #[test]
    fn serial_config_preserves_v3_defaults() {
        let cfg = SerialConfig::default();
        assert_eq!(cfg, SerialConfig::defaults());
        assert_eq!(cfg.baud_rate(), DEFAULT_BAUD_RATE);
        assert_eq!(cfg.timeout(), DEFAULT_IO_TIMEOUT);
        assert_eq!(cfg.baud_rate(), 115_200);
        assert_eq!(cfg.timeout(), Duration::from_millis(100));
    }

    #[test]
    fn serial_config_rejects_zero_baud_and_zero_timeout() {
        assert_eq!(
            SerialConfig::new(0, Duration::from_millis(100)),
            Err(SerialConfigError::ZeroBaudRate)
        );
        assert_eq!(
            SerialConfig::new(115_200, Duration::ZERO),
            Err(SerialConfigError::ZeroTimeout)
        );
        assert_eq!(
            SerialConfig::defaults().with_baud_rate(0),
            Err(SerialConfigError::ZeroBaudRate)
        );
        assert_eq!(
            SerialConfig::defaults().with_timeout(Duration::ZERO),
            Err(SerialConfigError::ZeroTimeout)
        );
    }

    #[test]
    fn serial_config_accepts_nonzero_custom_values() {
        let cfg = SerialConfig::new(9600, Duration::from_millis(50)).expect("valid config");
        assert_eq!(cfg.baud_rate(), 9600);
        assert_eq!(cfg.timeout(), Duration::from_millis(50));
        let cfg = cfg
            .with_baud_rate(57_600)
            .and_then(|c| c.with_timeout(Duration::from_secs(1)))
            .expect("still valid");
        assert_eq!(cfg.baud_rate(), 57_600);
        assert_eq!(cfg.timeout(), Duration::from_secs(1));
    }

    #[test]
    fn config_errors_carry_actionable_context() {
        let err = SerialError::from(SerialConfigError::ZeroBaudRate);
        assert!(err.to_string().contains("baud rate"));
        assert!(std::error::Error::source(&err).is_some());
        let err = SerialError::from(SerialConfigError::ZeroTimeout);
        assert!(err.to_string().contains("timeout"));
    }

    fn missing_port_name() -> &'static str {
        "/dev/silicon-bridge-no-such-uart-51"
    }

    #[test]
    fn open_missing_port_is_an_open_error_with_the_requested_name() {
        let err = FpgaBridge::open(missing_port_name()).expect_err("path must not exist");
        match err {
            SerialError::Open { ref port, .. } => assert_eq!(port, missing_port_name()),
            other => panic!("expected Open, got {other}"),
        }
        assert!(err.to_string().contains(missing_port_name()));
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn open_with_config_does_not_reject_non_usb_or_custom_names() {
        let cfg = SerialConfig::new(9600, Duration::from_millis(20)).expect("valid");
        // Paths that must not exist on CI, including names the USB-serial
        // heuristic rejects. A real `/dev/ttyS0` is avoided so the test
        // cannot accidentally open on-board UART.
        for name in [
            "/dev/cu.Bluetooth-Incoming-Port",
            "/dev/serial/by-id/usb-silicon-bridge-missing",
            missing_port_name(),
        ] {
            assert!(
                !is_fpga_port_name(name),
                "{name} should be an explicit custom path, not a heuristic match"
            );
            let err =
                FpgaBridge::open_with_config(name, cfg).expect_err("CI has no such serial device");
            match err {
                SerialError::Open { port, .. } => assert_eq!(port, name),
                other => panic!("explicit API must not reject {name} before open; got {other}"),
            }
        }
    }

    #[test]
    fn builder_validates_config_before_opening() {
        let err = FpgaBridge::builder("/dev/ttyUSB0")
            .baud_rate(0)
            .open()
            .expect_err("zero baud");
        assert!(matches!(
            err,
            SerialError::InvalidConfig(SerialConfigError::ZeroBaudRate)
        ));

        let err = FpgaBridgeBuilder::new("COM3")
            .timeout(Duration::ZERO)
            .open()
            .expect_err("zero timeout");
        assert!(matches!(
            err,
            SerialError::InvalidConfig(SerialConfigError::ZeroTimeout)
        ));
    }

    #[test]
    fn builder_defaults_match_serial_config_defaults() {
        let builder = FpgaBridge::builder("COM4");
        assert_eq!(builder.baud_rate, DEFAULT_BAUD_RATE);
        assert_eq!(builder.timeout, DEFAULT_IO_TIMEOUT);
        let custom = SerialConfig::new(38400, Duration::from_millis(250)).expect("valid");
        let builder = FpgaBridge::builder("COM4").config(custom);
        assert_eq!(builder.baud_rate, 38400);
        assert_eq!(builder.timeout, Duration::from_millis(250));
    }

    #[test]
    fn builder_open_failure_preserves_the_requested_port() {
        let err = FpgaBridge::builder(missing_port_name())
            .baud_rate(57_600)
            .timeout(Duration::from_millis(10))
            .open()
            .expect_err("missing port");
        match err {
            SerialError::Open { port, .. } => assert_eq!(port, missing_port_name()),
            other => panic!("expected Open, got {other}"),
        }
    }

    #[test]
    fn enumerate_errors_are_distinct_from_an_empty_port_list() {
        let empty = ports_from_available(Ok(Vec::new())).expect("empty is success");
        assert!(empty.is_empty());

        let source = serialport::Error::new(serialport::ErrorKind::Unknown, "libudev missing");
        let err = ports_from_available(Err(source)).expect_err("enumerator failed");
        match err {
            SerialError::Enumerate { ref source } => {
                assert!(source.to_string().contains("libudev"));
            }
            other => panic!("expected Enumerate, got {other}"),
        }
        assert!(err.to_string().contains("enumerate"));
        assert!(std::error::Error::source(&err).is_some());
    }

    fn port_info(name: &str, vid: Option<u16>) -> SerialPortInfo {
        let port_type = match vid {
            Some(vid) => SerialPortType::UsbPort(UsbPortInfo {
                vid,
                pid: 0x6010,
                serial_number: Some("test".into()),
                manufacturer: None,
                product: None,
            }),
            None => SerialPortType::Unknown,
        };
        SerialPortInfo {
            port_name: name.to_string(),
            port_type,
        }
    }

    #[test]
    fn selection_keeps_usb_serial_names_and_drops_others() {
        let mixed = vec![
            port_info("/dev/ttyUSB0", Some(VID_FTDI)),
            port_info("/dev/ttyS0", None),
            port_info("COM12", Some(0x10C4)),
            port_info("/dev/cu.usbserial-210319B", Some(VID_DIGILENT)),
            port_info("/dev/null", None),
        ];
        let selected: Vec<String> = select_usb_serial_ports(mixed)
            .into_iter()
            .map(|p| p.port_name)
            .collect();
        assert_eq!(
            selected,
            vec!["/dev/ttyUSB0", "COM12", "/dev/cu.usbserial-210319B",]
        );
    }

    #[test]
    fn list_serial_ports_does_not_require_a_board() {
        // Either the OS enumerator works (possibly an empty list) or it
        // returns a typed enumerate error. Neither path opens a port.
        match list_serial_ports() {
            Ok(ports) => {
                for info in &ports {
                    assert!(!info.port_name.is_empty());
                }
            }
            Err(SerialError::Enumerate { .. }) => {}
            Err(other) => panic!("list_serial_ports must not open devices: {other}"),
        }
    }

    #[test]
    fn find_fpga_ports_is_a_filter_over_enumeration_not_identity() {
        match find_fpga_ports() {
            Ok(ports) => {
                for info in ports {
                    assert!(
                        is_fpga_port_name(&info.port_name),
                        "{} passed the name heuristic only",
                        info.port_name
                    );
                }
            }
            Err(SerialError::Enumerate { .. }) => {}
            Err(other) => panic!("find_fpga_ports must not open devices: {other}"),
        }
    }

    #[test]
    fn probe_exhausted_error_lists_candidates_and_last_cause() {
        let last = SerialError::Open {
            port: "/dev/ttyUSB2".into(),
            source: serialport::Error::new(serialport::ErrorKind::NoDevice, "no device"),
        };
        let err = SerialError::ProbeExhausted {
            candidates: vec![
                "/dev/ttyUSB0".into(),
                "/dev/ttyUSB1".into(),
                "/dev/ttyUSB2".into(),
            ],
            last_error: Some(Box::new(last)),
        };
        let text = err.to_string();
        assert!(text.contains("/dev/ttyUSB0"));
        assert!(text.contains("last error"));
        assert!(text.contains("/dev/ttyUSB2"));
    }

    /// In-memory `SerialPort` for config failures and scripted Read/Write
    /// exchanges without hardware.
    struct MockPort {
        name: Option<String>,
        baud_rate: u32,
        timeout: Duration,
        fail_baud: bool,
        fail_timeout: bool,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
        read_chunks: VecDeque<io::Result<Vec<u8>>>,
        leftover: Vec<u8>,
        write_err: Option<io::ErrorKind>,
        clear_err: Option<serialport::ErrorKind>,
    }

    impl MockPort {
        fn ok(name: &str) -> Self {
            Self {
                name: Some(name.to_string()),
                baud_rate: DEFAULT_BAUD_RATE,
                timeout: DEFAULT_IO_TIMEOUT,
                fail_baud: false,
                fail_timeout: false,
                writes: Arc::new(Mutex::new(Vec::new())),
                read_chunks: VecDeque::new(),
                leftover: Vec::new(),
                write_err: None,
                clear_err: None,
            }
        }

        fn scripted(writes: Arc<Mutex<Vec<Vec<u8>>>>) -> Self {
            Self {
                name: Some("mock".into()),
                baud_rate: DEFAULT_BAUD_RATE,
                timeout: DEFAULT_IO_TIMEOUT,
                fail_baud: false,
                fail_timeout: false,
                writes,
                read_chunks: VecDeque::new(),
                leftover: Vec::new(),
                write_err: None,
                clear_err: None,
            }
        }

        fn unsupported(_kind: &str) -> serialport::Error {
            serialport::Error::new(serialport::ErrorKind::Unknown, "mock port: unsupported")
        }
    }

    impl io::Read for MockPort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.leftover.is_empty() {
                let n = buf.len().min(self.leftover.len());
                buf[..n].copy_from_slice(&self.leftover[..n]);
                self.leftover.drain(..n);
                return Ok(n);
            }
            match self.read_chunks.pop_front() {
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock: no scripted read",
                )),
                Some(Err(err)) => Err(err),
                Some(Ok(data)) if data.is_empty() => Ok(0),
                Some(Ok(data)) => {
                    let n = buf.len().min(data.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    if n < data.len() {
                        self.leftover.extend_from_slice(&data[n..]);
                    }
                    Ok(n)
                }
            }
        }
    }

    impl io::Write for MockPort {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.write_err {
                return Err(io::Error::new(kind, "mock: scripted write failure"));
            }
            self.writes.lock().expect("write log").push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SerialPort for MockPort {
        fn name(&self) -> Option<String> {
            self.name.clone()
        }

        fn baud_rate(&self) -> serialport::Result<u32> {
            Ok(self.baud_rate)
        }

        fn data_bits(&self) -> serialport::Result<DataBits> {
            Ok(DataBits::Eight)
        }

        fn flow_control(&self) -> serialport::Result<FlowControl> {
            Ok(FlowControl::None)
        }

        fn parity(&self) -> serialport::Result<Parity> {
            Ok(Parity::None)
        }

        fn stop_bits(&self) -> serialport::Result<StopBits> {
            Ok(StopBits::One)
        }

        fn timeout(&self) -> Duration {
            self.timeout
        }

        fn set_baud_rate(&mut self, baud_rate: u32) -> serialport::Result<()> {
            if self.fail_baud {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::InvalidInput,
                    "mock refused baud rate",
                ));
            }
            self.baud_rate = baud_rate;
            Ok(())
        }

        fn set_data_bits(&mut self, _data_bits: DataBits) -> serialport::Result<()> {
            Err(Self::unsupported("data bits"))
        }

        fn set_flow_control(&mut self, _flow_control: FlowControl) -> serialport::Result<()> {
            Err(Self::unsupported("flow control"))
        }

        fn set_parity(&mut self, _parity: Parity) -> serialport::Result<()> {
            Err(Self::unsupported("parity"))
        }

        fn set_stop_bits(&mut self, _stop_bits: StopBits) -> serialport::Result<()> {
            Err(Self::unsupported("stop bits"))
        }

        fn set_timeout(&mut self, timeout: Duration) -> serialport::Result<()> {
            if self.fail_timeout {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::InvalidInput,
                    "mock refused timeout",
                ));
            }
            self.timeout = timeout;
            Ok(())
        }

        fn write_request_to_send(&mut self, _level: bool) -> serialport::Result<()> {
            Ok(())
        }

        fn write_data_terminal_ready(&mut self, _level: bool) -> serialport::Result<()> {
            Ok(())
        }

        fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
            Ok(false)
        }

        fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
            Ok(false)
        }

        fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
            Ok(false)
        }

        fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
            Ok(false)
        }

        fn bytes_to_read(&self) -> serialport::Result<u32> {
            Ok(0)
        }

        fn bytes_to_write(&self) -> serialport::Result<u32> {
            Ok(0)
        }

        fn clear(&self, _buffer_to_clear: ClearBuffer) -> serialport::Result<()> {
            if let Some(kind) = self.clear_err {
                return Err(serialport::Error::new(kind, "mock: scripted clear failure"));
            }
            Ok(())
        }

        fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
            Err(Self::unsupported("clone"))
        }

        fn set_break(&self) -> serialport::Result<()> {
            Ok(())
        }

        fn clear_break(&self) -> serialport::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn from_port_marks_transport_open_without_protocol_verification() {
        let bridge = FpgaBridge::from_port(Box::new(MockPort::ok("mock0")));
        assert!(bridge.is_transport_open());
        assert!(
            bridge.is_active(),
            "open is not a ping; the latch starts true"
        );
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn from_port_with_config_applies_baud_and_timeout() {
        let cfg = SerialConfig::new(9600, Duration::from_millis(40)).expect("valid");
        let bridge =
            FpgaBridge::from_port_with_config(Box::new(MockPort::ok("mock0")), cfg).expect("apply");
        assert!(bridge.is_transport_open());
        assert_eq!(bridge.port.baud_rate().expect("baud"), 9600);
        assert_eq!(bridge.port.timeout(), Duration::from_millis(40));
    }

    #[test]
    fn from_port_with_config_reports_baud_failure() {
        let mut mock = MockPort::ok("mock-baud");
        mock.fail_baud = true;
        let err = FpgaBridge::from_port_with_config(Box::new(mock), SerialConfig::default())
            .expect_err("baud refused");
        match err {
            SerialError::Configure {
                ref port,
                operation,
                ref source,
            } => {
                assert_eq!(port, "mock-baud");
                assert_eq!(operation, SerialConfigureOp::BaudRate);
                assert!(source.to_string().contains("baud"));
            }
            other => panic!("expected Configure baud, got {other}"),
        }
        assert!(err.to_string().contains("mock-baud"));
        assert!(err.to_string().contains("baud"));
    }

    #[test]
    fn from_port_with_config_reports_timeout_failure() {
        let mut mock = MockPort::ok("mock-timeout");
        mock.fail_timeout = true;
        let err = FpgaBridge::from_port_with_config(Box::new(mock), SerialConfig::default())
            .expect_err("timeout refused");
        match err {
            SerialError::Configure {
                port,
                operation,
                ref source,
            } => {
                assert_eq!(port, "mock-timeout");
                assert_eq!(operation, SerialConfigureOp::Timeout);
                assert!(source.to_string().contains("timeout"));
            }
            other => panic!("expected Configure timeout, got {other}"),
        }
    }

    #[test]
    fn ping_does_not_run_during_from_port_construction() {
        // A mock that cannot read would make ping fail and latch inactive.
        let bridge = FpgaBridge::from_port(Box::new(MockPort::ok("mock0")));
        assert!(bridge.is_active());
        assert!(bridge.is_transport_open());
    }

    fn v3_zero_reply() -> Vec<u8> {
        vec![0u8; SILICON_BRIDGE_V3_RX_LEN]
    }

    #[test]
    fn captured_exchange_preserves_raw_frames_and_stops_on_timeout() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        let mut rx = v3_zero_reply();
        rx[0] = 0x80;
        rx[35] = 0x55;
        mock.read_chunks.push_back(Ok(rx.clone()));
        mock.read_chunks.push_back(Ok(rx.clone()));
        mock.read_chunks
            .push_back(Err(io::ErrorKind::TimedOut.into()));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        let layout = DenseQ88Layout::silicon_bridge_v3();
        let (wire, reply) = bridge.exchange_captured(&layout, &[1.; 16]).unwrap();
        assert_eq!(wire.request, writes.lock().unwrap()[0]);
        assert_eq!(wire.response, rx);
        assert_eq!(reply.switches, Some(0x55));
        let (wire, _) = bridge.exchange_words_v3(&[i16::MAX; 16]).unwrap();
        assert_eq!(&wire.request[..3], &[0xaa, 0x7f, 0xff]);
        assert!(matches!(bridge.exchange_captured(&layout, &[0.;16]),
            Err(ExchangeError::Read { source }) if source.kind() == io::ErrorKind::TimedOut));
        assert!(bridge.needs_recovery());
        assert_eq!(writes.lock().unwrap().len(), 3);
    }

    #[test]
    fn scripted_legacy_exchange_writes_once_and_returns_switches() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        let mut rx = v3_zero_reply();
        rx[0] = 0xFF;
        rx[1] = 0x00;
        rx[34] = 0x00;
        rx[35] = 0x42;
        mock.read_chunks.push_back(Ok(rx));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        let response = bridge
            .exchange_legacy(&[0.1; 16])
            .expect("scripted v3 reply");
        assert_eq!(response.potentials[0], -1.0);
        assert_eq!(response.switches, Some(0x0042));
        let log = writes.lock().expect("log");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0], encode_stimuli_legacy_v3(&[0.1; 16]));
    }

    #[test]
    fn scripted_short_reads_do_not_resend() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(vec![0u8; 10]));
        mock.read_chunks.push_back(Ok(vec![0u8; 10]));
        mock.read_chunks.push_back(Ok(vec![0u8; 16]));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        bridge.process_stimuli(&[0.0; 16]).expect("assembled");
        assert_eq!(writes.lock().expect("log").len(), 1);
    }

    #[test]
    fn scripted_eof_requires_recover_and_does_not_resend() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        assert!(matches!(
            bridge.process_stimuli(&[0.1; 16]),
            Err(ExchangeError::Read { .. })
        ));
        assert!(bridge.needs_recovery());
        assert_eq!(writes.lock().expect("log").len(), 1);
        assert!(matches!(
            bridge.process_stimuli(&[0.1; 16]),
            Err(ExchangeError::NeedsRecovery)
        ));
        assert_eq!(writes.lock().expect("log").len(), 1);
        bridge.recover().expect("clear");
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn failed_ping_can_recover_before_a_successful_exchange() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(Vec::new()));
        mock.read_chunks.push_back(Ok(v3_zero_reply()));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));

        assert!(!bridge.ping());
        assert!(!bridge.is_active());
        assert!(bridge.needs_recovery());
        assert_eq!(writes.lock().expect("log").len(), 1);
        assert!(matches!(
            bridge.process_stimuli(&[0.0; 16]),
            Err(ExchangeError::NotActive)
        ));
        assert_eq!(writes.lock().expect("log").len(), 1);

        bridge.recover().expect("clear");
        assert!(bridge.is_active());
        assert!(!bridge.needs_recovery());
        bridge
            .process_stimuli(&[0.0; 16])
            .expect("exchange after explicit recovery");
        assert_eq!(writes.lock().expect("log").len(), 2);
    }

    #[test]
    fn failed_recovery_keeps_ping_and_recovery_latches_set() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(Vec::new()));
        mock.clear_err = Some(serialport::ErrorKind::Unknown);
        let mut bridge = FpgaBridge::from_port(Box::new(mock));

        assert!(!bridge.ping());
        assert!(matches!(
            bridge.recover(),
            Err(ExchangeError::Recover { .. })
        ));
        assert!(!bridge.is_active());
        assert!(bridge.needs_recovery());
        assert!(matches!(
            bridge.process_stimuli(&[0.0; 16]),
            Err(ExchangeError::NotActive)
        ));
        assert_eq!(writes.lock().expect("log").len(), 1);
    }

    #[test]
    fn scripted_timeout_and_write_errors_propagate() {
        let mut mock = MockPort::scripted(Arc::new(Mutex::new(Vec::new())));
        mock.read_chunks
            .push_back(Err(io::Error::new(io::ErrorKind::TimedOut, "mock timeout")));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        match bridge.process_stimuli(&[0.0; 16]) {
            Err(ExchangeError::Read { ref source }) => {
                assert_eq!(source.kind(), io::ErrorKind::TimedOut);
            }
            other => panic!("expected Read timeout, got {other:?}"),
        }

        let mut mock = MockPort::scripted(Arc::new(Mutex::new(Vec::new())));
        mock.write_err = Some(io::ErrorKind::BrokenPipe);
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        assert!(matches!(
            bridge.process_stimuli(&[0.0; 16]),
            Err(ExchangeError::Write { .. })
        ));
        assert!(bridge.needs_recovery());
    }

    #[test]
    fn checked_exchange_rejects_wrong_length_before_any_write() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(v3_zero_reply()));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        let err = bridge
            .exchange(&DenseQ88Layout::silicon_bridge_v3(), &[0.1; 15])
            .expect_err("wrong length");
        assert!(matches!(
            err,
            ExchangeError::Codec(CodecError::WrongInputLength {
                expected: 16,
                actual: 15
            })
        ));
        assert!(writes.lock().expect("log").is_empty());
        assert!(!bridge.needs_recovery());
        assert!(bridge.is_active());
    }

    fn v4_layout() -> DenseQ88Layout {
        DenseQ88Layout::dense(4, 10).expect("layout")
    }

    fn v4_reply(request_id: u32) -> Vec<u8> {
        let layout = v4_layout();
        let payload = vec![0u8; layout.rx_len().expect("rx")];
        let mut frame = vec![crate::UART_V4_SYNC, crate::UART_V4_VERSION];
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        frame.extend_from_slice(&request_id.to_be_bytes());
        frame.extend_from_slice(&payload);
        let crc = crate::crc16_ccitt_false(&frame[1..]);
        frame.extend_from_slice(&crc.to_be_bytes());
        frame
    }

    #[test]
    fn v4_exchange_is_refused_without_opt_in_and_writes_nothing() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        assert!(!bridge.is_uart_v4_enabled());
        assert!(matches!(
            bridge.exchange_v4(&v4_layout(), 1, &[0.0; 4]),
            Err(ExchangeError::UartV4NotEnabled)
        ));
        assert!(writes.lock().expect("log").is_empty());
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn v4_exchange_writes_v4_frame_once_and_default_path_stays_v3() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(v4_reply(0xDEAD_BEEF)));
        mock.read_chunks.push_back(Ok(v3_zero_reply()));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        bridge.enable_uart_v4();
        bridge
            .exchange_v4(&v4_layout(), 0xDEAD_BEEF, &[0.5; 4])
            .expect("v4 reply");
        bridge.process_stimuli(&[0.1; 16]).expect("v3 still works");
        let log = writes.lock().expect("log");
        assert_eq!(log.len(), 2);
        assert_eq!(
            log[0],
            encode_request_v4(&v4_layout(), 0xDEAD_BEEF, &[0.5; 4]).expect("frame")
        );
        assert_eq!(log[1], encode_stimuli_legacy_v3(&[0.1; 16]));
    }

    #[test]
    fn v4_reply_with_wrong_id_requires_recovery() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(v4_reply(8)));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        bridge.enable_uart_v4();
        assert!(matches!(
            bridge.exchange_v4(&v4_layout(), 7, &[0.0; 4]),
            Err(ExchangeError::Codec(CodecError::RequestIdMismatch { .. }))
        ));
        assert!(bridge.needs_recovery());
        assert_eq!(writes.lock().expect("log").len(), 1);
    }

    #[test]
    fn v4_encode_error_happens_before_write() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        bridge.enable_uart_v4();
        assert!(matches!(
            bridge.exchange_v4(&v4_layout(), 1, &[0.0; 3]),
            Err(ExchangeError::Codec(CodecError::WrongInputLength { .. }))
        ));
        assert!(writes.lock().expect("log").is_empty());
    }

    #[test]
    fn route_entry_write_emits_one_five_byte_frame_and_never_reads() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        bridge.write_route_entry(3, 0xC003).expect("route write");
        let log = writes.lock().expect("log");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0], vec![0xA5, 0x03, 0x03, 0xC0, 0x03]);
    }

    #[test]
    fn route_entry_rejects_bad_input_before_any_write() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        assert!(matches!(
            bridge.write_route_entry(16, 0xC000),
            Err(ExchangeError::InvalidRoute(
                crate::AerRouteError::AddressOutOfRange { address: 16 }
            ))
        ));
        assert!(matches!(
            bridge.write_route_entry(2, 0xC010),
            Err(ExchangeError::InvalidRoute(
                crate::AerRouteError::ReservedBits { address: 2, .. }
            ))
        ));
        assert!(writes.lock().expect("log").is_empty());
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn route_table_write_sends_sixteen_frames_in_address_order() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        bridge
            .write_route_table(&AerRouteTable::identity())
            .expect("identity table");
        let log = writes.lock().expect("log");
        assert_eq!(log.len(), 16);
        for (address, frame) in log.iter().enumerate() {
            let a = address as u8;
            assert_eq!(frame[..3], [0xA5, 0x03, a]);
            assert_eq!(frame[3..5], (0xC000 | a as u16).to_be_bytes());
        }
    }

    #[test]
    fn route_table_rejects_over_budget_plan_before_any_write() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut words = [0xC000u16; 16];
        words[0] = 0x8001;
        words[1] = 0x8000; // 0 <-> 1 cycle
        let table = AerRouteTable::from_words(&words).expect("words parse");
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        assert!(matches!(
            bridge.write_route_table(&table),
            Err(ExchangeError::InvalidRoute(
                crate::AerRouteError::OverBudget { .. }
            ))
        ));
        assert!(writes.lock().expect("log").is_empty());
    }

    #[test]
    fn route_write_io_failure_latches_recovery_without_resend() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.write_err = Some(io::ErrorKind::BrokenPipe);
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        assert!(matches!(
            bridge.write_route_entry(0, 0xC000),
            Err(ExchangeError::Write { .. })
        ));
        assert!(bridge.needs_recovery());
        assert!(matches!(
            bridge.write_route_entry(0, 0xC000),
            Err(ExchangeError::NeedsRecovery)
        ));
        assert_eq!(writes.lock().expect("log").len(), 0);
    }

    fn scripted_ram_dump(target: RamReadTarget, address: u8, words: &[i16]) -> Vec<u8> {
        let mut frame = encode_ram_read(target, address, words.len() as u16)
            .expect("scripted request")
            .to_vec();
        for word in words {
            frame.extend_from_slice(&word.to_be_bytes());
        }
        frame
    }

    #[test]
    fn ram_read_writes_five_bytes_and_decodes_the_echoed_dump() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks.push_back(Ok(scripted_ram_dump(
            RamReadTarget::Weight,
            0x10,
            &[0xBEEF_u16 as i16, -256, 0x0080, 0x7FFF],
        )));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        let dump = bridge
            .read_ram_words(RamReadTarget::Weight, 0x10, 4)
            .expect("scripted dump");
        assert_eq!(dump.target, RamReadTarget::Weight);
        assert_eq!(dump.start_address, 0x10);
        assert_eq!(dump.words, vec![0xBEEF_u16 as i16, -256, 0x0080, 0x7FFF]);
        let log = writes.lock().expect("log");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0], vec![0xA6, 0x00, 0x10, 0x00, 0x04]);
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn ram_read_rejects_zero_count_before_any_write() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = FpgaBridge::from_port(Box::new(MockPort::scripted(Arc::clone(&writes))));
        assert!(matches!(
            bridge.read_ram_words(RamReadTarget::Leak, 0x00, 0),
            Err(ExchangeError::Codec(CodecError::ZeroReadLength))
        ));
        assert!(writes.lock().expect("log").is_empty());
        assert!(!bridge.needs_recovery());
    }

    #[test]
    fn ram_read_echo_mismatch_latches_recovery_without_resend() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        // Bytes that are not the echoed request: a stale 36-byte response
        // streamed ahead of the dump reads exactly the same way on the wire.
        mock.read_chunks
            .push_back(Ok(vec![0x11; ram_dump_frame_len(2)]));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        assert!(matches!(
            bridge.read_ram_words(RamReadTarget::Threshold, 0x03, 2),
            Err(ExchangeError::Codec(CodecError::ReadEchoMismatch { .. }))
        ));
        assert!(bridge.needs_recovery());
        assert_eq!(writes.lock().expect("log").len(), 1);
        assert!(matches!(
            bridge.read_ram_words(RamReadTarget::Threshold, 0x03, 2),
            Err(ExchangeError::NeedsRecovery)
        ));
    }

    #[test]
    fn ram_read_io_failure_latches_recovery() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = MockPort::scripted(Arc::clone(&writes));
        mock.read_chunks
            .push_back(Err(io::Error::new(io::ErrorKind::TimedOut, "mock timeout")));
        let mut bridge = FpgaBridge::from_port(Box::new(mock));
        assert!(matches!(
            bridge.read_ram_words(RamReadTarget::Weight, 0x00, 4),
            Err(ExchangeError::Read { .. })
        ));
        assert!(bridge.needs_recovery());
    }
}
