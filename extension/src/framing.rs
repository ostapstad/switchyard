// Tinycast wire framing: uint32-LE length prefix + raw UTF-8 JSON, 8 MiB cap.
// Empty read at a frame boundary is a clean EOF; any partial read is fatal corruption.
use std::io::{self, Read, Write};

pub const MAX_FRAME: usize = 8 * 1024 * 1024; // 8,388,608 bytes, body only

#[derive(Debug)]
pub enum FramingError {
    Io(io::Error),
    Corrupt(String),
    TooLarge(usize),
}

impl std::fmt::Display for FramingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FramingError::Io(e) => write!(f, "io: {e}"),
            FramingError::Corrupt(m) => write!(f, "corrupt frame: {m}"),
            FramingError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds the 8 MiB cap"),
        }
    }
}

impl std::error::Error for FramingError {}

/// Read one frame. `Ok(None)` = clean EOF at a frame boundary; anything else is fatal.
pub fn read_frame(r: &mut impl Read) -> Result<Option<Vec<u8>>, FramingError> {
    let mut header = [0u8; 4];
    match r.read(&mut header[..1]) {
        Ok(0) => return Ok(None), // clean EOF at a frame boundary
        Ok(_) => {}
        Err(ref e) if e.kind() == io::ErrorKind::Interrupted => return read_frame(r),
        Err(e) => return Err(FramingError::Io(e)),
    }
    read_exact(r, &mut header[1..])?;
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(FramingError::Corrupt(format!("length {len} outside 1..=8388608")));
    }
    let mut body = vec![0u8; len];
    read_exact(r, &mut body)?;
    Ok(Some(body))
}

fn read_exact(r: &mut impl Read, buf: &mut [u8]) -> Result<(), FramingError> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(FramingError::Corrupt(format!(
                    "partial read: {} of {} bytes",
                    filled,
                    buf.len()
                )))
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FramingError::Io(e)),
        }
    }
    Ok(())
}

/// Write one frame. Size-checks before writing: never emit a partial frame.
pub fn write_frame(w: &mut impl Write, body: &[u8]) -> Result<(), FramingError> {
    if body.len() > MAX_FRAME {
        return Err(FramingError::TooLarge(body.len()));
    }
    let mut header = (body.len() as u32).to_le_bytes().to_vec();
    header.extend_from_slice(body);
    w.write_all(&header).map_err(FramingError::Io)?;
    w.flush().map_err(FramingError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut buf: Vec<u8> = Vec::new();
        write_frame(&mut buf, b"{\"type\":\"finish\"}").unwrap();
        write_frame(&mut buf, b"[]").unwrap();
        let mut cur = buf.as_slice();
        let f1 = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(f1, b"{\"type\":\"finish\"}");
        let f2 = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(f2, b"[]");
        assert!(read_frame(&mut cur).unwrap().is_none()); // EOF
    }

    #[test]
    fn little_endian_header() {
        let mut buf: Vec<u8> = Vec::new();
        write_frame(&mut buf, b"ab").unwrap();
        assert_eq!(&buf[..4], &[2, 0, 0, 0]);
    }

    #[test]
    fn clean_eof_at_boundary() {
        let mut empty: &[u8] = &[];
        assert!(read_frame(&mut empty).unwrap().is_none());
    }

    #[test]
    fn partial_header_is_corrupt() {
        let mut cur: &[u8] = &[1, 2]; // 2 of 4 header bytes
        assert!(matches!(read_frame(&mut cur), Err(FramingError::Corrupt(_))));
    }

    #[test]
    fn partial_body_is_corrupt() {
        let mut cur: &[u8] = &[5, 0, 0, 0, b'h', b'i']; // says 5, gives 2
        assert!(matches!(read_frame(&mut cur), Err(FramingError::Corrupt(_))));
    }

    #[test]
    fn zero_and_oversized_lengths_are_corrupt() {
        let mut zero: &[u8] = &[0, 0, 0, 0];
        assert!(matches!(read_frame(&mut zero), Err(FramingError::Corrupt(_))));
        let mut big: &[u8] = &(MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(matches!(read_frame(&mut big), Err(FramingError::Corrupt(_))));
    }

    #[test]
    fn oversized_write_is_rejected() {
        let mut buf: Vec<u8> = Vec::new();
        let body = vec![0u8; MAX_FRAME + 1];
        assert!(matches!(write_frame(&mut buf, &body), Err(FramingError::TooLarge(_))));
        assert!(buf.is_empty()); // nothing written
    }

    #[test]
    fn max_size_frame_is_accepted() {
        let mut buf: Vec<u8> = Vec::new();
        let body = vec![b'x'; MAX_FRAME];
        write_frame(&mut buf, &body).unwrap();
        let mut cur = buf.as_slice();
        assert_eq!(read_frame(&mut cur).unwrap().unwrap().len(), MAX_FRAME);
    }
}
