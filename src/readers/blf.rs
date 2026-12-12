use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use flate2::read::{GzDecoder, ZlibDecoder};

use crate::error::{Error, LogFormat, ParseErrorKind, ParseLocation, Result};
use crate::frame::{CanFrame, CanFrameSource};
use crate::time::parse_blf_system_time;

const FILE_HEADER_SIZE: usize = 72;
const OBJECT_HEADER_SIZE: usize = 16;
const LOG_CONTAINER: u32 = 10;
const CAN_MESSAGE: u32 = 1;
const CAN_MESSAGE2: u32 = 86;
const CAN_FD_MESSAGE: u32 = 100;
const CAN_FD_MESSAGE_64: u32 = 101;

const NO_COMPRESSION: u16 = 0;
const ZLIB_DEFLATE: u16 = 2;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

const CAN_ID_EXTENDED: u32 = 0x8000_0000;
const CAN_ID_MASK: u32 = 0x1fff_ffff;
const REMOTE_FLAG: u8 = 0x80;
const TIME_TEN_MICROS: u32 = 1;

pub struct BlfReader<R> {
    reader: R,
    object_buf: Vec<u8>,
    container_buf: Vec<u8>,
    tail: Vec<u8>,
    container_pos: usize,
    offset: u64,
    start_time_ns: Option<i64>,
}

impl BlfReader<BufReader<File>> {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::new(BufReader::new(File::open(path)?))
    }
}

impl<R: Read> BlfReader<R> {
    pub fn new(mut reader: R) -> Result<Self> {
        let mut header = [0u8; FILE_HEADER_SIZE];
        reader.read_exact(&mut header)?;

        if &header[0..4] != b"LOGG" {
            return Err(blf_error(0, ParseErrorKind::MalformedRecord));
        }

        let header_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if header_size < FILE_HEADER_SIZE {
            return Err(blf_error(0, ParseErrorKind::MalformedRecord));
        }

        let start_time_ns = parse_blf_system_time(&header[40..56]);

        if header_size > FILE_HEADER_SIZE {
            skip_exact(&mut reader, header_size - FILE_HEADER_SIZE)?;
        }

        Ok(Self {
            reader,
            object_buf: Vec::new(),
            container_buf: Vec::new(),
            tail: Vec::new(),
            container_pos: 0,
            offset: header_size as u64,
            start_time_ns,
        })
    }

    fn read_container(&mut self) -> Result<bool> {
        loop {
            let mut header = [0u8; OBJECT_HEADER_SIZE];
            if !read_exact_or_eof(&mut self.reader, &mut header)? {
                return Ok(false);
            }

            if &header[0..4] != b"LOBJ" {
                return Err(blf_error(self.offset, ParseErrorKind::MalformedRecord));
            }

            let object_size =
                u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
            let object_type = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);

            if object_size < OBJECT_HEADER_SIZE {
                return Err(blf_error(self.offset, ParseErrorKind::MalformedRecord));
            }

            let body_len = object_size - OBJECT_HEADER_SIZE;
            self.object_buf.clear();
            self.object_buf.resize(body_len, 0);
            self.reader.read_exact(&mut self.object_buf)?;

            let padding = object_size % 4;
            if padding != 0 {
                let mut pad = [0u8; 4];
                self.reader.read_exact(&mut pad[..padding])?;
            }

            self.offset = self.offset.saturating_add((object_size + padding) as u64);

            if object_type != LOG_CONTAINER {
                continue;
            }

            if body_len < 16 {
                return Err(blf_error(self.offset, ParseErrorKind::MalformedRecord));
            }

            let method = u16::from_le_bytes([self.object_buf[0], self.object_buf[1]]);
            let uncompressed_size = u32::from_le_bytes([
                self.object_buf[8],
                self.object_buf[9],
                self.object_buf[10],
                self.object_buf[11],
            ]) as usize;

            self.container_buf.clear();
            if !self.tail.is_empty() {
                self.container_buf.extend_from_slice(&self.tail);
                self.tail.clear();
            }

            match method {
                NO_COMPRESSION => self.container_buf.extend_from_slice(&self.object_buf[16..]),
                ZLIB_DEFLATE => {
                    self.container_buf.reserve(uncompressed_size);
                    let compressed = &self.object_buf[16..];
                    if compressed.starts_with(&GZIP_MAGIC) {
                        let mut decoder = GzDecoder::new(compressed);
                        decoder.read_to_end(&mut self.container_buf)?;
                    } else {
                        let mut decoder = ZlibDecoder::new(compressed);
                        decoder.read_to_end(&mut self.container_buf)?;
                    }
                }
                _ => {
                    self.container_buf.clear();
                    continue;
                }
            }

            if self.container_buf.is_empty() {
                continue;
            }

            self.container_pos = 0;
            return Ok(true);
        }
    }
}

impl<R: Read> CanFrameSource for BlfReader<R> {
    fn start_time_ns(&self) -> Option<i64> {
        self.start_time_ns
    }

    fn next_frame_into(&mut self, out: &mut CanFrame) -> Result<bool> {
        loop {
            if self.container_pos < self.container_buf.len() {
                match parse_object(&self.container_buf, self.container_pos)? {
                    Parsed::Frame(frame, next) => {
                        self.container_pos = next;
                        *out = frame;
                        return Ok(true);
                    }
                    Parsed::Skip(next) => {
                        self.container_pos = next;
                        continue;
                    }
                    Parsed::Incomplete => {
                        self.tail.clear();
                        self.tail
                            .extend_from_slice(&self.container_buf[self.container_pos..]);
                        self.container_pos = self.container_buf.len();
                    }
                }
            }

            if !self.read_container()? {
                if self.tail.is_empty() {
                    return Ok(false);
                }
                return Err(blf_error(self.offset, ParseErrorKind::UnexpectedEof));
            }
        }
    }
}

enum Parsed {
    Frame(CanFrame, usize),
    Skip(usize),
    Incomplete,
}

fn parse_object(data: &[u8], pos: usize) -> Result<Parsed> {
    if pos + OBJECT_HEADER_SIZE > data.len() {
        return Ok(Parsed::Incomplete);
    }

    if &data[pos..pos + 4] != b"LOBJ" {
        return Err(blf_error(pos as u64, ParseErrorKind::MalformedRecord));
    }

    let object_size = read_u32(data, pos + 8)
        .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?
        as usize;
    let object_type = read_u32(data, pos + 12)
        .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;

    if object_size < OBJECT_HEADER_SIZE {
        return Err(blf_error(pos as u64, ParseErrorKind::MalformedRecord));
    }

    let end = pos + object_size;
    if end > data.len() {
        return Ok(Parsed::Incomplete);
    }

    let header_version = read_u16(data, pos + 6)
        .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;

    let mut cursor = pos + OBJECT_HEADER_SIZE;
    let (flags, relative_timestamp) = match header_version {
        1 => {
            if cursor + 16 > end {
                return Err(blf_error(pos as u64, ParseErrorKind::MalformedRecord));
            }
            let flags = read_u32(data, cursor)
                .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;
            let timestamp = read_u64(data, cursor + 8)
                .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;
            cursor += 16;
            (flags, timestamp)
        }
        2 => {
            if cursor + 24 > end {
                return Err(blf_error(pos as u64, ParseErrorKind::MalformedRecord));
            }
            let flags = read_u32(data, cursor)
                .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;
            let timestamp = read_u64(data, cursor + 8)
                .ok_or_else(|| blf_error(pos as u64, ParseErrorKind::MalformedRecord))?;
            cursor += 24;
            (flags, timestamp)
        }
        _ => return Ok(Parsed::Skip(end)),
    };

    let timestamp_ns = if flags == TIME_TEN_MICROS {
        relative_timestamp.saturating_mul(10_000)
    } else {
        relative_timestamp
    };

    let frame = match object_type {
        CAN_MESSAGE | CAN_MESSAGE2 => parse_can_message(data, cursor, end, timestamp_ns)?,
        CAN_FD_MESSAGE => parse_can_fd_message(data, cursor, end, timestamp_ns)?,
        CAN_FD_MESSAGE_64 => parse_can_fd_message_64(data, cursor, end, timestamp_ns)?,
        _ => None,
    };

    Ok(match frame {
        Some(frame) => Parsed::Frame(frame, end),
        None => Parsed::Skip(end),
    })
}

fn parse_can_message(
    data: &[u8],
    cursor: usize,
    end: usize,
    timestamp_ns: u64,
) -> Result<Option<CanFrame>> {
    if cursor + 16 > end {
        return Err(blf_error(cursor as u64, ParseErrorKind::InvalidPayload));
    }

    let channel = read_u16(data, cursor)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidChannel))?;
    let flags = data[cursor + 2];
    let dlc = data[cursor + 3];
    let raw_id = read_u32(data, cursor + 4)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidId))?;
    let is_rtr = (flags & REMOTE_FLAG) != 0;
    let len = if is_rtr { 0 } else { usize::from(dlc.min(8)) };
    let data_start = cursor + 8;

    if data_start + len > end {
        return Err(blf_error(cursor as u64, ParseErrorKind::InvalidPayload));
    }

    let mut frame = CanFrame {
        timestamp_ns,
        channel: channel.saturating_sub(1),
        id: raw_id & CAN_ID_MASK,
        is_extended: (raw_id & CAN_ID_EXTENDED) != 0,
        is_rtr,
        is_error_frame: false,
        is_fd: false,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if len != 0 {
        frame.data[..len].copy_from_slice(&data[data_start..data_start + len]);
        frame.len = len as u8;
    }

    Ok(Some(frame))
}

fn parse_can_fd_message(
    data: &[u8],
    cursor: usize,
    end: usize,
    timestamp_ns: u64,
) -> Result<Option<CanFrame>> {
    if cursor + 84 > end {
        return Err(blf_error(cursor as u64, ParseErrorKind::InvalidPayload));
    }

    let channel = read_u16(data, cursor)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidChannel))?;
    let flags = data[cursor + 2];
    let dlc = data[cursor + 3];
    let raw_id = read_u32(data, cursor + 4)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidId))?;
    let fd_flags = data[cursor + 13];
    let valid_bytes = usize::from(data[cursor + 14]);
    let is_rtr = (flags & REMOTE_FLAG) != 0;
    let len = if is_rtr {
        0
    } else {
        valid_bytes.min(64).min(end - (cursor + 20))
    };
    let data_start = cursor + 20;

    let mut frame = CanFrame {
        timestamp_ns,
        channel: channel.saturating_sub(1),
        id: raw_id & CAN_ID_MASK,
        is_extended: (raw_id & CAN_ID_EXTENDED) != 0,
        is_rtr,
        is_error_frame: false,
        is_fd: (fd_flags & 0x01) != 0,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if len != 0 {
        frame.data[..len].copy_from_slice(&data[data_start..data_start + len]);
        frame.len = len as u8;
    }

    Ok(Some(frame))
}

fn parse_can_fd_message_64(
    data: &[u8],
    cursor: usize,
    end: usize,
    timestamp_ns: u64,
) -> Result<Option<CanFrame>> {
    if cursor + 40 > end {
        return Err(blf_error(cursor as u64, ParseErrorKind::InvalidPayload));
    }

    let channel = u16::from(data[cursor]);
    let dlc = data[cursor + 1];
    let valid_bytes = usize::from(data[cursor + 2]);
    let raw_id = read_u32(data, cursor + 4)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidId))?;
    let flags = read_u32(data, cursor + 12)
        .ok_or_else(|| blf_error(cursor as u64, ParseErrorKind::InvalidPayload))?;
    let is_rtr = (flags & 0x0010) != 0;
    let data_start = cursor + 40;
    let available = end - data_start;
    let len = if is_rtr {
        0
    } else {
        valid_bytes.min(64).min(available)
    };

    let mut frame = CanFrame {
        timestamp_ns,
        channel: channel.saturating_sub(1),
        id: raw_id & CAN_ID_MASK,
        is_extended: (raw_id & CAN_ID_EXTENDED) != 0,
        is_rtr,
        is_error_frame: false,
        is_fd: (flags & 0x1000) != 0,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if len != 0 {
        frame.data[..len].copy_from_slice(&data[data_start..data_start + len]);
        frame.len = len as u8;
    }

    Ok(Some(frame))
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buffer: &mut [u8]) -> io::Result<bool> {
    let mut read = 0;

    while read < buffer.len() {
        let count = reader.read(&mut buffer[read..])?;
        if count == 0 {
            if read == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated BLF object",
            ));
        }
        read += count;
    }

    Ok(true)
}

fn skip_exact<R: Read>(reader: &mut R, mut len: usize) -> io::Result<()> {
    let mut buffer = [0u8; 64];

    while len > 0 {
        let chunk = len.min(buffer.len());
        reader.read_exact(&mut buffer[..chunk])?;
        len -= chunk;
    }

    Ok(())
}

fn blf_error(offset: u64, kind: ParseErrorKind) -> Error {
    Error::Parse {
        format: LogFormat::Blf,
        location: ParseLocation::ByteOffset(offset),
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::{GzEncoder, ZlibEncoder};
    use std::io::{Cursor, Write};

    fn put_u16(data: &mut [u8], offset: usize, value: u16) {
        data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(data: &mut [u8], offset: usize, value: u64) {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn can_message_object() -> Vec<u8> {
        let mut object = vec![0u8; 48];
        object[0..4].copy_from_slice(b"LOBJ");
        put_u16(&mut object, 4, 16);
        put_u16(&mut object, 6, 1);
        put_u32(&mut object, 8, 48);
        put_u32(&mut object, 12, CAN_MESSAGE);
        put_u32(&mut object, 16, 0);
        put_u64(&mut object, 24, 1000);
        put_u16(&mut object, 32, 1);
        object[34] = 0;
        object[35] = 2;
        put_u32(&mut object, 36, 0x123);
        object[40] = 0xAA;
        object[41] = 0xBB;
        object
    }

    fn wrap_body(body: Vec<u8>) -> Vec<u8> {
        let object_size = 16 + body.len();
        let padding = object_size % 4;

        let mut file = vec![0u8; FILE_HEADER_SIZE];
        file[0..4].copy_from_slice(b"LOGG");
        put_u32(&mut file, 4, FILE_HEADER_SIZE as u32);

        let mut header = vec![0u8; 16];
        header[0..4].copy_from_slice(b"LOBJ");
        put_u16(&mut header, 4, 16);
        put_u16(&mut header, 6, 1);
        put_u32(&mut header, 8, object_size as u32);
        put_u32(&mut header, 12, LOG_CONTAINER);

        file.extend_from_slice(&header);
        file.extend_from_slice(&body);
        file.resize(file.len() + padding, 0);
        file
    }

    fn wrap_container(inner: &[u8], compressed: bool) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        put_u16(&mut body, 0, if compressed { ZLIB_DEFLATE } else { 0 });
        put_u32(&mut body, 8, inner.len() as u32);

        if compressed {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(inner).unwrap();
            body.extend_from_slice(&encoder.finish().unwrap());
        } else {
            body.extend_from_slice(inner);
        }

        wrap_body(body)
    }

    fn wrap_gzip_container(inner: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        put_u16(&mut body, 0, ZLIB_DEFLATE);
        put_u32(&mut body, 8, inner.len() as u32);

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(inner).unwrap();
        body.extend_from_slice(&encoder.finish().unwrap());

        wrap_body(body)
    }

    #[test]
    fn parses_can_message_object() {
        let object = can_message_object();
        let Parsed::Frame(frame, next) = parse_object(&object, 0).unwrap() else {
            panic!("expected frame");
        };

        assert_eq!(next, object.len());
        assert_eq!(frame.timestamp_ns, 1000);
        assert_eq!(frame.channel, 0);
        assert_eq!(frame.id, 0x123);
        assert_eq!(frame.len, 2);
        assert_eq!(frame.payload(), &[0xAA, 0xBB][..]);
    }

    #[test]
    fn reads_uncompressed_and_compressed_containers() {
        for compressed in [false, true] {
            let file = wrap_container(&can_message_object(), compressed);
            let mut reader = BlfReader::new(Cursor::new(file)).unwrap();
            let mut frame = CanFrame::default();

            assert!(reader.next_frame_into(&mut frame).unwrap());
            assert_eq!(frame.id, 0x123);
            assert_eq!(frame.payload(), &[0xAA, 0xBB][..]);
            assert!(!reader.next_frame_into(&mut frame).unwrap());
        }
    }

    #[test]
    fn reads_gzip_container_as_compatibility_fallback() {
        let file = wrap_gzip_container(&can_message_object());
        let mut reader = BlfReader::new(Cursor::new(file)).unwrap();
        let mut frame = CanFrame::default();

        assert!(reader.next_frame_into(&mut frame).unwrap());
        assert_eq!(frame.id, 0x123);
        assert_eq!(frame.payload(), &[0xAA, 0xBB][..]);
        assert!(!reader.next_frame_into(&mut frame).unwrap());
    }

    #[test]
    fn parses_can_fd_message_64_object() {
        let mut object = vec![0u8; 80];
        object[0..4].copy_from_slice(b"LOBJ");
        put_u16(&mut object, 4, 16);
        put_u16(&mut object, 6, 1);
        put_u32(&mut object, 8, 80);
        put_u32(&mut object, 12, CAN_FD_MESSAGE_64);
        put_u32(&mut object, 16, 0);
        put_u64(&mut object, 24, 2000);

        object[32] = 1;
        object[33] = 8;
        object[34] = 8;
        put_u32(&mut object, 36, 0x456);
        put_u32(&mut object, 44, 0x1000);
        object[72..80].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

        let Parsed::Frame(frame, _) = parse_object(&object, 0).unwrap() else {
            panic!("expected frame");
        };

        assert_eq!(frame.id, 0x456);
        assert!(frame.is_fd);
        assert_eq!(frame.len, 8);
        assert_eq!(frame.payload(), &[1, 2, 3, 4, 5, 6, 7, 8][..]);
    }
}
