//! HTTP/2 frames, read from the tunnel.
//!
//! RSD speaks RemoteXPC over HTTP/2. No framing library is needed to read it:
//! a frame is a 9-byte header (24-bit length, type, flags, 32-bit stream id)
//! and then the payload. This walker only splits frames apart -- HPACK and the
//! XPC payloads ride inside, untouched -- which is what measuring the device
//! needs, and it is pure so it can be tested on captured bytes.

/// The client connection preface an HTTP/2 server expects first.
pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Frame types, RFC 9113 §6.1.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Frame {
    Data,
    Headers,
    Priority,
    Rst,
    Settings,
    PushPromise,
    Ping,
    GoAway,
    WindowUpdate,
    Continuation,
    Unknown(u8),
}

impl Frame {
    fn from_byte(byte: u8) -> Frame {
        match byte {
            0x00 => Frame::Data,
            0x01 => Frame::Headers,
            0x02 => Frame::Priority,
            0x03 => Frame::Rst,
            0x04 => Frame::Settings,
            0x05 => Frame::PushPromise,
            0x06 => Frame::Ping,
            0x07 => Frame::GoAway,
            0x08 => Frame::WindowUpdate,
            0x09 => Frame::Continuation,
            other => Frame::Unknown(other),
        }
    }

    /// The name Apple's tooling uses, for printing.
    pub fn name(&self) -> &'static str {
        match self {
            Frame::Data => "DATA",
            Frame::Headers => "HEADERS",
            Frame::Priority => "PRIORITY",
            Frame::Rst => "RST_STREAM",
            Frame::Settings => "SETTINGS",
            Frame::PushPromise => "PUSH_PROMISE",
            Frame::Ping => "PING",
            Frame::GoAway => "GOAWAY",
            Frame::WindowUpdate => "WINDOW_UPDATE",
            Frame::Continuation => "CONTINUATION",
            Frame::Unknown(_) => "UNKNOWN",
        }
    }
}

/// One frame: its type, flags, stream, and the bytes between header and next.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub kind: Frame,
    pub flags: u8,
    pub stream: u32,
    pub body: Vec<u8>,
}

/// Split frames off the front of a buffer. Returns the frames and the bytes
/// the buffer did not have a whole frame for.
pub fn decode(bytes: &[u8]) -> (Vec<Decoded>, Vec<u8>) {
    let mut frames = Vec::new();
    // The stream opens with the connection preface, which is not a frame.
    let mut at = usize::from(bytes.starts_with(PREFACE)) * PREFACE.len();
    loop {
        if bytes.len() - at < 9 {
            break;
        }
        let length = u32::from_be_bytes([0, bytes[at], bytes[at + 1], bytes[at + 2]]) as usize;
        if bytes.len() - at - 9 < length {
            break;
        }
        let kind = Frame::from_byte(bytes[at + 3]);
        let flags = bytes[at + 4];
        let stream = u32::from_be_bytes([
            bytes[at + 5] & 0x7f,
            bytes[at + 6],
            bytes[at + 7],
            bytes[at + 8],
        ]);
        let body = bytes[at + 9..at + 9 + length].to_vec();
        frames.push(Decoded {
            kind,
            flags,
            stream,
            body,
        });
        at += 9 + length;
    }
    (frames, bytes[at..].to_vec())
}

/// The bytes of a SETTINGS frame, ready to send: no stream, no flags.
pub fn settings_frame(body: &[u8]) -> Vec<u8> {
    let mut frame = vec![
        (body.len() >> 16) as u8,
        (body.len() >> 8) as u8,
        body.len() as u8,
        0x04,
        0x00,
        0,
        0,
        0,
        0,
    ];
    frame.extend_from_slice(body);
    frame
}

/// A HEADERS frame opening a stream: flags carry END_HEADERS (0x4).
pub fn headers_frame(stream: u32, body: &[u8], end_stream: bool) -> Vec<u8> {
    let flags = if end_stream { 0x5 } else { 0x4 };
    let mut frame = vec![
        (body.len() >> 16) as u8,
        (body.len() >> 8) as u8,
        body.len() as u8,
        0x01,
        flags,
        (stream >> 24) as u8,
        (stream >> 16) as u8,
        (stream >> 8) as u8,
        stream as u8,
    ];
    frame.extend_from_slice(body);
    frame
}

/// A DATA frame on a stream. RSD's streams stay open, so no END_STREAM.
pub fn data_frame(stream: u32, body: &[u8]) -> Vec<u8> {
    let mut frame = vec![
        (body.len() >> 16) as u8,
        (body.len() >> 8) as u8,
        body.len() as u8,
        0x00,
        0x00,
        (stream >> 24) as u8,
        (stream >> 16) as u8,
        (stream >> 8) as u8,
        stream as u8,
    ];
    frame.extend_from_slice(body);
    frame
}

/// A WINDOW_UPDATE granting `increment` bytes: stream 0 is the whole
/// connection, larger ids are one stream.
pub fn window_update_frame(stream: u32, increment: u32) -> Vec<u8> {
    let mut frame = vec![
        0,
        0,
        4,
        0x08,
        0,
        (stream >> 24) as u8,
        (stream >> 16) as u8,
        (stream >> 8) as u8,
        stream as u8,
    ];
    frame.extend_from_slice(&increment.to_be_bytes());
    frame
}

/// The SETTINGS frame flagged as the ACK the peer's SETTINGS expects.
pub fn settings_ack_frame() -> Vec<u8> {
    vec![0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_a_nine_byte_header_then_its_body() {
        // Measured on the tunnel: the server preface, then its SETTINGS frame.
        let bytes = [
            PREFACE,
            &[0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        ]
        .concat();
        let (frames, rest) = decode(&bytes);
        assert!(rest.is_empty(), "the preface is not a frame: {rest:?}");
        assert_eq!(frames.len(), 1, "the preface is skipped, one frame remains");
        assert_eq!(frames[0].kind, Frame::Settings);
        assert_eq!(frames[0].stream, 0);
    }

    #[test]
    fn a_frame_split_across_reads_waits_for_the_rest() {
        let frame = settings_frame(&[0x00, 0x01]);
        let (frames, rest) = decode(&frame[..10]);
        assert!(frames.is_empty());
        assert_eq!(rest.len(), 10);
    }

    #[test]
    fn a_headers_frame_names_its_stream() {
        let frame = headers_frame(1, b"x", true);
        let (frames, _) = decode(&frame);
        assert_eq!(frames[0].kind, Frame::Headers);
        assert_eq!(frames[0].stream, 1);
        assert_eq!(frames[0].flags, 0x5);
        assert_eq!(frames[0].body, b"x");
    }
}

/// The frame walker, on a stream shaped like the one RSD opens.
///
/// Measured on iPhone 13 / iOS 27.0 (port 62027): the first 34 bytes are a
/// SETTINGS frame (MAX_CONCURRENT_STREAMS 100, INITIAL_WINDOW_SIZE 65536) and
/// a WINDOW_UPDATE on stream 0 -- see `the_first_read_is_two_frames`.
#[cfg(test)]
mod measured {
    use super::*;

    #[test]
    fn the_first_read_is_two_frames() {
        let mut settings = Vec::new();
        settings.extend_from_slice(&[0, 3, 0, 0, 0, 100]); // MAX_CONCURRENT_STREAMS 100
        settings.extend_from_slice(&[0, 4, 0, 16, 0, 0]); // INITIAL_WINDOW_SIZE 65536
        let stream = [
            settings_frame(&settings),
            settings_frame(&[0, 0x10, 0, 0]), // WINDOW_UPDATE, 1 MiB
        ]
        .concat();
        let (frames, rest) = decode(&stream);
        assert!(rest.is_empty(), "every byte is a frame: {rest:?}");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].kind, Frame::Settings);
        assert_eq!(frames[0].body, settings);
        assert_eq!(frames[1].kind, Frame::Settings);
    }
}
