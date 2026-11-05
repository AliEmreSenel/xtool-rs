//! CoreDevice's process stdout/stderr socket, independent of debugger traffic.

use std::io::{Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::JoinHandle;
use std::time::Duration;

use xkit::{Error, Result};

pub struct Console {
    pub id: [u8; 16],
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Console {
    pub fn start(udid: Option<String>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut announced = false;
            let result = super::with_tunnel(udid.as_deref(), &mut |net, rsd| {
                let service = rsd
                    .services
                    .iter()
                    .find(|s| s.name == "com.apple.coredevice.openstdiosocket")
                    .ok_or_else(|| {
                        Error::msg(
                            "app console service unavailable; mount the developer image first",
                        )
                    })?;
                // Raw service: the first 16 bytes identify this output socket.
                let mut stream = net.connect(service.port)?;
                let mut id = [0; 16];
                stream.read_exact(&mut id)?;
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(());
                }
                tx.send(Ok(id))
                    .map_err(|_| Error::msg("console launch was cancelled"))?;
                announced = true;
                forward_output(
                    |bytes| stream.try_read(bytes),
                    &mut std::io::stdout(),
                    &cancelled,
                )
                .map_err(Into::into)
            });
            if !announced {
                let _ = tx.send(Err(result
                    .as_ref()
                    .err()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "console closed during startup".into())));
            }
            result
        });
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(id)) => Ok(Self {
                id,
                stop,
                worker: Some(worker),
            }),
            result => {
                stop.store(true, Ordering::Relaxed);
                // On timeout the worker may still be inside tunnel setup. It
                // owns its resources, observes cancellation before publishing
                // the socket, and closes them when that bounded setup returns.
                if worker.is_finished() {
                    let _ = worker.join();
                }
                Err(Error::msg(match result {
                    Ok(Err(message)) => message,
                    Err(e) => format!("app console startup failed: {e}"),
                    _ => unreachable!(),
                }))
            }
        }
    }

    pub fn wait(mut self) -> Result<()> {
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| Error::msg("app console worker panicked"))?
    }

    pub fn finish(self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.wait()
    }
}

fn forward_output(
    mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
    output: &mut impl Write,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut bytes = [0; 8192];
    let mut drained = 0;
    loop {
        match read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                // No line buffering or lossy UTF-8 decoding. Drain available
                // output even on cancellation, so the final fragment survives.
                output.write_all(&bytes[..n])?;
                output.flush()?;
                if stop.load(Ordering::Relaxed) {
                    drained += n;
                    if drained >= 65536 {
                        return Ok(());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Err(error)) => eprintln!("app console: {error}"),
                Err(_) => eprintln!("app console worker panicked"),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[derive(Default)]
    struct Capture {
        bytes: Vec<u8>,
        flushes: usize,
    }
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn preserves_partial_lines_split_unicode_and_binary_bytes_until_eof() {
        let expected = [
            "stdout without newline; stderr café 日本語 🚀\r\n".as_bytes(),
            b"\x00\xff",
        ]
        .concat();
        let mut reads = expected.iter();
        let mut idle = true;
        let mut output = Capture::default();
        forward_output(
            |buffer| {
                if idle {
                    idle = false;
                    return Err(ErrorKind::WouldBlock.into());
                }
                if let Some(&b) = reads.next() {
                    buffer[0] = b;
                    Ok(1)
                } else {
                    Ok(0)
                }
            },
            &mut output,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(output.bytes, expected);
        assert_eq!(output.flushes, expected.len());
    }

    #[test]
    fn cancellation_drains_pending_bytes_then_stops_without_waiting_for_eof() {
        let mut pending = true;
        let mut output = Vec::new();
        forward_output(
            |buffer| {
                if pending {
                    pending = false;
                    buffer[..4].copy_from_slice(b"tail");
                    Ok(4)
                } else {
                    Err(ErrorKind::WouldBlock.into())
                }
            },
            &mut output,
            &AtomicBool::new(true),
        )
        .unwrap();
        assert_eq!(output, b"tail");
    }

    #[test]
    fn disconnection_is_an_error_rather_than_a_successful_app_exit() {
        let error = forward_output(
            |_| Err(ErrorKind::ConnectionReset.into()),
            &mut Vec::new(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
    }
}
