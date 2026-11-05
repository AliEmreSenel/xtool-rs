//! Talking to a paired iOS device from Linux.
//!
//! The stack, bottom to top:
//! - [`usbmux`]: the usbmuxd control socket. It enumerates devices and opens
//!   TCP tunnels to them; after a `Connect` the *same* socket is the tunnel.
//! - [`lockdown`]: lockdownd on port 62078. Handshake, pairing, session start
//!   (TLS) and launching device services on their own tunnels.
//! - [`services`]: the services themselves — AFC (files), installation_proxy
//!   (install/uninstall/lookup), mobile_image_mounter (DDI), misagent
//!   (provisioning profiles) and debugserver (launch/attach).
//!
//! Everything here is synchronous `std::net`/`std::os::unix`. The CLI wraps
//! calls in `tokio::task::spawn_blocking` so the device work never blocks the
//! async runtime, and the module has no tokio dependency at all.
//!
//! Wire protocols implemented from the the reference library sources:
//! usbmuxd's 16-byte little-endian header + XML plist, lockdownd's 4-byte
//! big-endian length + XML plist, AFC's `CFA6LPAA` 40-byte header, the raw
//! GDB remote serial protocol of debugserver.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use openssl::ssl::{SslOptions, SslStream, SslVerifyMode};

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

pub mod afc;
pub mod coredevice;
pub mod ddi;
pub mod h2;
pub mod lockdown;
pub mod pairing;
pub mod rsd;
pub mod services;
pub mod tunnel;
pub mod usbmux;
pub mod xpc;

pub use lockdown::Lockdown;

pub const LOCKDOWN_PORT: u16 = 62078;

/// The default label sent to lockdownd.
pub const LABEL: &str = "xtool";

pub const SVC_AFC: &str = "com.apple.afc";
pub const SVC_INSTALLATION: &str = "com.apple.mobile.installation_proxy";
pub const SVC_IMAGE_MOUNTER: &str = "com.apple.mobile.mobile_image_mounter";
pub const SVC_MISAGENT: &str = "com.apple.misagent";
pub const SVC_HOUSE_ARREST: &str = "com.apple.mobile.house_arrest";
pub const SVC_HEARTBEAT: &str = "com.apple.mobile.heartbeat";
pub const SVC_SYSLOG: &str = "com.apple.syslog_relay";
pub const SVC_NOTIFICATION: &str = "com.apple.mobile.notification_proxy";
pub const SVC_DEBUGSERVER_SECURE: &str = "com.apple.debugserver.DVTSecureSocketProxy";
pub const SVC_DEBUGSERVER: &str = "com.apple.debugserver";
pub const SVC_INSTRUMENTS_SECURE: &str = "com.apple.instruments.remoteserver.DVTSecureSocketProxy";
pub const SVC_INSTRUMENTS: &str = "com.apple.instruments.remoteserver";
/// The tunnel entry point iOS 17.4+ exposes over lockdown. Measured on
/// iPhone 13 / iOS 27.0: `StartService` answers TLS, and the `CDTunnel`
/// handshake on that stream names the tunnel's two IPv6 ends and the
/// RemoteServiceDiscovery port. The old name
/// `com.apple.coredevice.coredeviceproxy` is not a service (measured
/// `InvalidService`) — this one is.
pub const SVC_COREDEVICE_PROXY: &str = "com.apple.internal.devicecompute.CoreDeviceProxy";

/// A byte stream to a device service: plain, wrapped in the TLS session
/// lockdownd asked for, or taken away (a service consumed the stream).
pub enum Stream {
    Plain(UnixStream),
    Tls(SslStream<UnixStream>),
    Closed,
}

impl Stream {
    pub fn plain(stream: UnixStream) -> Result<Stream> {
        Ok(Stream::Plain(stream))
    }

    /// Bound how long a read may block. The tunnel's poll loop runs on this
    /// clock: without an idle tick a stack with nothing to do never returns.
    pub fn set_read_timeout(&mut self, timeout: Option<std::time::Duration>) -> Result<()> {
        match self {
            Stream::Plain(stream) => stream.set_read_timeout(timeout)?,
            Stream::Tls(stream) => stream.get_mut().set_read_timeout(timeout)?,
            Stream::Closed => {}
        }
        Ok(())
    }

    /// Wrap `stream` in the client TLS session pairing requires: present the
    /// root + host certificates, authenticate nothing, and tolerate the very
    /// old TLS the device speaks.
    pub fn tls(
        stream: UnixStream,
        root_cert_pem: &[u8],
        host_cert_pem: &[u8],
        root_key_pem: &[u8],
    ) -> Result<Stream> {
        tls_connect(stream, root_cert_pem, host_cert_pem, root_key_pem).map(Stream::Tls)
    }

    /// Take back the raw socket, dropping any TLS wrapper.    ///
    /// Instruments services talk RawSocket on the bare tunnel, so they need
    /// the socket itself.
    pub fn into_plain(self) -> Result<UnixStream> {
        match self {
            Stream::Plain(s) => Ok(s),
            // openssl 0.10 has no SslStream::into_inner; a duplicate of the
            // socket serves the same purpose (the TLS session is dropped).
            Stream::Tls(s) => Ok(s.get_ref().try_clone()?),
            Stream::Closed => Err(Error::msg("the device stream is gone")),
        }
    }

    /// Send one plist with the 4-byte big-endian length lockdownd and the
    /// plist-based services use.
    pub fn send_plist(&mut self, value: &plist::Value) -> Result<()> {
        let body = crate::plistx::encode_xml(value)?;
        send_frame(self, &body)
    }

    /// Receive one length-prefixed plist. Replies arrive as binary plists,
    /// which [`plistx::decode`] accepts alongside XML.
    pub fn recv_plist(&mut self) -> Result<plist::Value> {
        recv_plist(self)
    }

    /// Ask lockdownd/a service for a result and turn its `Error` key into a
    /// [`Error::Device`].
    pub fn check_result(&mut self, value: plist::Value) -> Result<plist::Dictionary> {
        let dict = plistx::expect_dict(value)?;
        if let Some(name) = dict.str("Error") {
            let description = dict
                .str("ErrorDescription")
                .unwrap_or("no description")
                .to_owned();
            return Err(device_error(name.to_owned(), description));
        }
        Ok(dict)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            Stream::Closed => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the device stream was taken by a service",
            )),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            Stream::Closed => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the device stream was taken by a service",
            )),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            Stream::Closed => Ok(()),
        }
    }
}

/// Read exactly `buf.len()` bytes, refusing a clean EOF.
fn read_exact(stream: &mut Stream, buf: &mut [u8]) -> Result<()> {
    stream.read_exact(buf)?;
    Ok(())
}

/// The TLS client context pairing requires: the root certificate in the
/// leaf slot (matching the root private key), the host certificate in the
/// chain, and tolerance for the very old TLS the device speaks. Lockdown's
/// session socket rides it, and so does the tunnel's RemoteXPC TLS upgrade —
/// every TLS door on a paired device presents the same chain.
pub fn tls_context(
    root_cert_pem: &[u8],
    host_cert_pem: &[u8],
    root_key_pem: &[u8],
) -> Result<openssl::ssl::SslContext> {
    use openssl::ssl::{SslContextBuilder, SslMethod};
    use openssl::x509::X509;

    let mut builder = SslContextBuilder::new(SslMethod::tls())?;
    builder.set_verify(SslVerifyMode::NONE);
    // TLS 1.0/1.2 only, and permissive enough for the device's stack.
    builder.set_options(
        SslOptions::NO_TLSV1_1
            | SslOptions::NO_TLSV1_3
            // SSL_OP_LEGACY_SERVER_CONNECT has no named constant.
            | SslOptions::from_bits_retain(0x4)
            | SslOptions::IGNORE_UNEXPECTED_EOF,
    );
    builder.set_security_level(0);
    // The reference library's chain: the root certificate in the leaf slot
    // (matching the root private key), the host certificate after it.
    let root = X509::from_pem(root_cert_pem)?;
    let host = X509::from_pem(host_cert_pem)?;
    let key = openssl::pkey::PKey::private_key_from_pem(root_key_pem)?;
    builder.set_certificate(&root)?;
    builder.add_extra_chain_cert(host)?;
    builder.set_private_key(&key)?;
    Ok(builder.build())
}

/// Open a client TLS session over any stream. The handshake runs right
/// away: `Ssl::connect` sends the ClientHello, while `SslStream::new`
/// alone leaves the session uninitialized and the first write fails with
/// ssl_write_internal:uninitialized (measured on the iPhone14,7 iOS 27.0).
pub fn tls_connect<S: Read + Write + std::fmt::Debug>(
    stream: S,
    root_cert_pem: &[u8],
    host_cert_pem: &[u8],
    root_key_pem: &[u8],
) -> Result<SslStream<S>> {
    let ctx = tls_context(root_cert_pem, host_cert_pem, root_key_pem)?;
    let ssl = openssl::ssl::Ssl::new(&ctx)?;
    ssl.connect(stream)
        .map_err(|e| Error::msg(format!("the device TLS handshake failed: {e}")))
}

fn write_all(stream: &mut Stream, buf: &[u8]) -> Result<()> {
    stream.write_all(buf)?;
    stream.flush()?;
    Ok(())
}

/// The framing the plist services use: a big-endian u32 length, then the
/// plist bytes. Lockdownd's [`Stream`] and the tunnel's `Conn` both carry
/// it, so the services speak through one pair of helpers.
pub(crate) fn send_frame<S: Write>(stream: &mut S, body: &[u8]) -> Result<()> {
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body);
    stream.write_all(&frame)?;
    stream.flush()?;
    Ok(())
}

/// One length-prefixed plist (binary and XML answers both decode).
pub(crate) fn recv_plist<S: Read>(stream: &mut S) -> Result<plist::Value> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > 1 << 26 {
        return Err(Error::msg(format!("device announced a {len}-byte plist")));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    plistx::decode(&body)
}

/// Turn a lockdownd/instproxy `Error` string into our error type.
fn device_error(name: String, description: String) -> Error {
    Error::Device { name, description }
}
