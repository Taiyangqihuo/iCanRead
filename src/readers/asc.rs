use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::error::{Error, LogFormat, ParseErrorKind, ParseLocation, Result};
use crate::frame::{CanFrame, CanFrameSource};
use crate::time::parse_asc_date;

const FD_PAYLOAD_LEN: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

pub struct AscReader<R> {
    reader: R,
    line: Vec<u8>,
    line_no: u64,
    base: u32,
    relative_timestamps: bool,
    last_timestamp_ns: u64,
    start_time_ns: Option<i64>,
}

impl AscReader<BufReader<File>> {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::new(BufReader::new(File::open(path)?)))
    }
}

impl<R: BufRead> AscReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::with_capacity(256),
            line_no: 0,
            base: 16,
            relative_timestamps: false,
            last_timestamp_ns: 0,
            start_time_ns: None,
        }
    }
}

impl<R: BufRead> CanFrameSource for AscReader<R> {
    fn start_time_ns(&self) -> Option<i64> {
        self.start_time_ns
    }

    fn next_frame_into(&mut self, out: &mut CanFrame) -> Result<bool> {
        loop {
            self.line.clear();
            let read = self.reader.read_until(b'\n', &mut self.line)?;
            if read == 0 {
                return Ok(false);
            }

            self.line_no += 1;
            let line = trim_eol(&self.line);
            if line.is_empty() || is_comment(line) {
                continue;
            }

            let mut tokens = Tokens::new(line);
            let Some(first) = tokens.next() else {
                continue;
            };

            if first.eq_ignore_ascii_case(b"base") {
                let (base, relative) = parse_base_header(&mut tokens);
                if let Some(base) = base {
                    self.base = base;
                }
                if let Some(relative) = relative {
                    self.relative_timestamps = relative;
                }
                continue;
            }

            if first.eq_ignore_ascii_case(b"begin") {
                if self.relative_timestamps {
                    self.last_timestamp_ns = 0;
                }
                continue;
            }

            if first.eq_ignore_ascii_case(b"date") {
                if self.start_time_ns.is_none() {
                    self.start_time_ns = parse_asc_date(line);
                }
                continue;
            }

            if first.eq_ignore_ascii_case(b"end")
                || first.eq_ignore_ascii_case(b"internal")
                || first.eq_ignore_ascii_case(b"no")
            {
                continue;
            }

            let Some(timestamp_ns) = parse_seconds_ns(first) else {
                continue;
            };

            let Some(second) = tokens.next() else {
                continue;
            };

            let timestamp_ns = if self.relative_timestamps {
                self.last_timestamp_ns = self.last_timestamp_ns.saturating_add(timestamp_ns);
                self.last_timestamp_ns
            } else {
                timestamp_ns
            };

            if second.eq_ignore_ascii_case(b"CANFD") {
                let Some(channel_token) = tokens.next() else {
                    return Err(asc_error(self.line_no, ParseErrorKind::InvalidChannel));
                };
                let channel = parse_channel(channel_token, self.line_no)?;

                if let Some(frame) =
                    parse_fd(&mut tokens, timestamp_ns, channel, self.base, self.line_no)?
                {
                    *out = frame;
                    return Ok(true);
                }
            } else if parse_u64_dec(second).is_some() {
                let channel = parse_channel(second, self.line_no)?;

                if let Some(frame) =
                    parse_classic(&mut tokens, timestamp_ns, channel, self.base, self.line_no)?
                {
                    *out = frame;
                    return Ok(true);
                }
            }
        }
    }
}

fn parse_base_header(tokens: &mut Tokens<'_>) -> (Option<u32>, Option<bool>) {
    let mut base = None;
    let mut relative = None;

    if let Some(token) = tokens.next() {
        if token.eq_ignore_ascii_case(b"dec") {
            base = Some(10);
        } else if token.eq_ignore_ascii_case(b"hex") {
            base = Some(16);
        }
    }

    while let Some(token) = tokens.next() {
        if token.eq_ignore_ascii_case(b"timestamps") {
            if let Some(value) = tokens.next() {
                relative = Some(value.eq_ignore_ascii_case(b"relative"));
            }
            break;
        }
    }

    (base, relative)
}

fn parse_classic(
    tokens: &mut Tokens<'_>,
    timestamp_ns: u64,
    channel: u16,
    base: u32,
    line_no: u64,
) -> Result<Option<CanFrame>> {
    let Some(first) = tokens.next() else {
        return Ok(None);
    };

    if first.eq_ignore_ascii_case(b"ErrorFrame") {
        return Ok(None);
    }

    let mut id_token = first;
    if is_direction(first) {
        let Some(token) = tokens.next() else {
            return Err(asc_error(line_no, ParseErrorKind::InvalidId));
        };
        id_token = token;
    }

    if id_token.eq_ignore_ascii_case(b"ErrorFrame") {
        return Ok(None);
    }

    if let Some(next) = tokens.peek()
        && is_direction(next)
    {
        let _ = tokens.next();
    }

    let Some(marker) = tokens.next() else {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    };

    if marker.eq_ignore_ascii_case(b"ErrorFrame") {
        return Ok(None);
    }

    let (id, is_extended) =
        parse_id(id_token, base).ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidId))?;

    let (dlc, len, is_rtr) =
        if marker.eq_ignore_ascii_case(b"d") || marker.eq_ignore_ascii_case(b"r") {
            let Some(dlc_token) = tokens.next() else {
                return Err(asc_error(line_no, ParseErrorKind::InvalidDlc));
            };
            let dlc = parse_u8_radix(dlc_token, base)
                .filter(|&value| value <= 8)
                .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidDlc))?;

            if marker.eq_ignore_ascii_case(b"r") {
                (dlc, 0, true)
            } else {
                (dlc, dlc, false)
            }
        } else if let Some(dlc) = parse_u8_radix(marker, base) {
            if dlc > 8 {
                return Err(asc_error(line_no, ParseErrorKind::InvalidDlc));
            }
            (dlc, dlc, false)
        } else {
            return Ok(None);
        };

    let mut frame = CanFrame {
        timestamp_ns,
        channel,
        id,
        is_extended,
        is_rtr,
        is_error_frame: false,
        is_fd: false,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if !is_rtr {
        read_data(tokens, len, base, line_no, &mut frame.data)?;
        frame.len = len;
    }

    Ok(Some(frame))
}

fn parse_fd(
    tokens: &mut Tokens<'_>,
    timestamp_ns: u64,
    channel: u16,
    base: u32,
    line_no: u64,
) -> Result<Option<CanFrame>> {
    let Some(first) = tokens.next() else {
        return Ok(None);
    };

    if first.eq_ignore_ascii_case(b"ErrorFrame") {
        return Ok(None);
    }

    let mut id_token = first;
    if is_direction(first) {
        let Some(token) = tokens.next() else {
            return Err(asc_error(line_no, ParseErrorKind::InvalidId));
        };
        id_token = token;
    }

    if id_token.eq_ignore_ascii_case(b"ErrorFrame") {
        return Ok(None);
    }

    if let Some(next) = tokens.peek()
        && is_direction(next)
    {
        let _ = tokens.next();
    }

    let (id, is_extended) =
        parse_id(id_token, base).ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidId))?;

    let Some(mut brs_token) = tokens.next() else {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    };

    if !is_bit_token(brs_token) {
        brs_token = tokens
            .next()
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::MalformedRecord))?;
    }

    if !is_bit_token(brs_token) {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    }

    let Some(esi_token) = tokens.next() else {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    };
    if !is_bit_token(esi_token) {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    }

    let Some(marker_or_dlc) = tokens.next() else {
        return Err(asc_error(line_no, ParseErrorKind::MalformedRecord));
    };

    let (dlc, len, is_rtr) = if marker_or_dlc.eq_ignore_ascii_case(b"d") {
        let (dlc, len) = parse_fd_data_header(tokens, line_no)?;
        (dlc, len, false)
    } else if marker_or_dlc.eq_ignore_ascii_case(b"r") {
        let Some(dlc_token) = tokens.next() else {
            return Err(asc_error(line_no, ParseErrorKind::InvalidDlc));
        };
        let dlc = parse_u8_radix(dlc_token, base)
            .filter(|&value| value <= 15)
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidDlc))?;
        (dlc, 0, true)
    } else {
        let dlc = parse_u8_radix(marker_or_dlc, base)
            .filter(|&value| value <= 15)
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidDlc))?;
        let Some(len_token) = tokens.next() else {
            return Err(asc_error(line_no, ParseErrorKind::InvalidPayload));
        };
        let len = parse_u64_dec(len_token)
            .filter(|&value| value <= 64)
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidPayload))?
            as u8;
        (dlc, len, false)
    };

    let mut frame = CanFrame {
        timestamp_ns,
        channel,
        id,
        is_extended,
        is_rtr,
        is_error_frame: false,
        is_fd: true,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if !is_rtr {
        read_data(tokens, len, base, line_no, &mut frame.data)?;
        frame.len = len;
    }

    Ok(Some(frame))
}

fn read_data(
    tokens: &mut Tokens<'_>,
    len: u8,
    base: u32,
    line_no: u64,
    data: &mut [u8; 64],
) -> Result<()> {
    for slot in data.iter_mut().take(len as usize) {
        let token = tokens
            .next()
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidPayload))?;
        *slot = parse_u8_radix(token, base)
            .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidPayload))?;
    }
    Ok(())
}

fn parse_channel(token: &[u8], line_no: u64) -> Result<u16> {
    let value =
        parse_u64_dec(token).ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidChannel))?;
    if value > u16::MAX as u64 {
        return Err(asc_error(line_no, ParseErrorKind::InvalidChannel));
    }
    Ok(value.saturating_sub(1) as u16)
}

fn parse_seconds_ns(token: &[u8]) -> Option<u64> {
    let dot = token.iter().position(|&byte| byte == b'.');
    let (whole, fraction) = match dot {
        Some(index) => (&token[..index], Some(&token[index + 1..])),
        None => (token, None),
    };

    let seconds = parse_u64_dec(whole)?;
    let mut nanoseconds = seconds.checked_mul(1_000_000_000)?;

    if let Some(fraction) = fraction {
        if fraction.is_empty() {
            return None;
        }

        let digits = fraction.len().min(9);
        let value = parse_u64_dec(&fraction[..digits])?;
        let scale = 10u64.pow(digits as u32);
        nanoseconds = nanoseconds.checked_add(value.checked_mul(1_000_000_000)? / scale)?;
    }

    Some(nanoseconds)
}

fn parse_id(token: &[u8], base: u32) -> Option<(u32, bool)> {
    let (token, extended_suffix) = match token.last() {
        Some(b'x' | b'X') => (&token[..token.len() - 1], true),
        _ => (token, false),
    };

    if token.is_empty() {
        return None;
    }

    let value = parse_u32_radix(token, base)?;
    if value > 0x1fff_ffff {
        return None;
    }

    let is_extended = extended_suffix || token.len() >= 8 || value > 0x7ff;
    Some((value, is_extended))
}

fn parse_u8_radix(token: &[u8], base: u32) -> Option<u8> {
    let value = parse_u32_radix(token, base)?;
    (value <= u8::MAX as u32).then_some(value as u8)
}

fn parse_u32_radix(token: &[u8], base: u32) -> Option<u32> {
    match base {
        10 => parse_u64_dec(token).and_then(|value| u32::try_from(value).ok()),
        16 => parse_hex(token),
        _ => None,
    }
}

fn parse_hex(token: &[u8]) -> Option<u32> {
    if token.is_empty() {
        return None;
    }

    let mut value = 0u32;
    for &byte in token {
        value = value.checked_mul(16)?.checked_add(hex_digit(byte)?)?;
    }
    Some(value)
}

fn parse_u64_dec(token: &[u8]) -> Option<u64> {
    if token.is_empty() {
        return None;
    }

    let mut value = 0u64;
    for &byte in token {
        let digit = match byte {
            b'0'..=b'9' => u64::from(byte - b'0'),
            _ => return None,
        };
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    Some(value)
}

fn hex_digit(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a') + 10),
        b'A'..=b'F' => Some(u32::from(byte - b'A') + 10),
        _ => None,
    }
}

fn parse_fd_data_header(tokens: &mut Tokens<'_>, line_no: u64) -> Result<(u8, u8)> {
    let first_token = tokens
        .next()
        .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidPayload))?;
    let first = parse_u64_dec(first_token)
        .filter(|&value| value <= 64)
        .ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidPayload))?;

    if first <= 15
        && let Some(second_token) = tokens.peek()
        && let Some(second) = parse_u64_dec(second_token)
        && second <= 64
        && u64::from(dlc_to_len(first as u8)) == second
    {
        let _ = tokens.next();
        return Ok((first as u8, second as u8));
    }

    let len = first as u8;
    let dlc = len_to_dlc(len).ok_or_else(|| asc_error(line_no, ParseErrorKind::InvalidDlc))?;
    Ok((dlc, len))
}

fn dlc_to_len(dlc: u8) -> u8 {
    FD_PAYLOAD_LEN[(dlc & 0x0f) as usize]
}

fn len_to_dlc(len: u8) -> Option<u8> {
    FD_PAYLOAD_LEN
        .iter()
        .position(|&value| value == len)
        .map(|index| index as u8)
}

fn is_direction(token: &[u8]) -> bool {
    token.eq_ignore_ascii_case(b"Rx") || token.eq_ignore_ascii_case(b"Tx")
}

fn is_bit_token(token: &[u8]) -> bool {
    token == b"0" || token == b"1"
}

fn is_comment(line: &[u8]) -> bool {
    line.starts_with(b"//") || line.starts_with(b";") || line.starts_with(b"#")
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &line[..end]
}

fn asc_error(line: u64, kind: ParseErrorKind) -> Error {
    Error::Parse {
        format: LogFormat::Asc,
        location: ParseLocation::Line(line),
        kind,
    }
}

struct Tokens<'a> {
    line: &'a [u8],
    pos: usize,
}

impl<'a> Tokens<'a> {
    fn new(line: &'a [u8]) -> Self {
        Self { line, pos: 0 }
    }

    fn next(&mut self) -> Option<&'a [u8]> {
        while self.pos < self.line.len() && self.line[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }

        if self.pos == self.line.len() {
            return None;
        }

        let start = self.pos;
        while self.pos < self.line.len() && !self.line[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }

        Some(&self.line[start..self.pos])
    }

    fn peek(&mut self) -> Option<&'a [u8]> {
        let mark = self.pos;
        let token = self.next();
        self.pos = mark;
        token
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn first_frame(input: &[u8]) -> CanFrame {
        let mut reader = AscReader::new(Cursor::new(input));
        let mut frame = CanFrame::default();
        assert!(reader.next_frame_into(&mut frame).unwrap());
        frame
    }

    #[test]
    fn parses_classic_can_frame() {
        let frame = first_frame(
            b"date Thu Dec 03 10:00:00 2026\n\
              base hex timestamps absolute\n\
              internal events logged\n\
              0.010000 1 100 Rx d 8 00 11 22 33 44 55 66 77\n",
        );

        assert_eq!(frame.timestamp_ns, 10_000_000);
        assert_eq!(frame.channel, 0);
        assert_eq!(frame.id, 0x100);
        assert!(!frame.is_extended);
        assert!(!frame.is_fd);
        assert_eq!(frame.dlc, 8);
        assert_eq!(frame.len, 8);
        assert_eq!(
            frame.payload(),
            &[0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77][..]
        );
    }

    #[test]
    fn parses_extended_id_suffix() {
        let frame = first_frame(
            b"base hex timestamps absolute\n\
              0.020000 2 18FF0102x Tx d 2 AA BB\n",
        );

        assert_eq!(frame.channel, 1);
        assert_eq!(frame.id, 0x18ff0102);
        assert!(frame.is_extended);
        assert_eq!(frame.len, 2);
        assert_eq!(frame.payload(), &[0xaa, 0xbb][..]);
    }

    #[test]
    fn parses_can_fd_frame() {
        let frame = first_frame(
            b"base hex timestamps absolute\n\
              0.030000 CANFD 1 Rx 123 0 1 9 12 00 01 02 03 04 05 06 07 08 09 0A 0B\n",
        );

        assert_eq!(frame.timestamp_ns, 30_000_000);
        assert_eq!(frame.id, 0x123);
        assert!(frame.is_fd);
        assert_eq!(frame.dlc, 9);
        assert_eq!(frame.len, 12);
        assert_eq!(frame.payload(), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11][..]);
    }

    #[test]
    fn parses_can_fd_dlc_and_length_layout() {
        let mut input = String::from(
            "base hex timestamps absolute\n\
             0.239482 CANFD 5 1c2 Rx 0 0 d 15 64",
        );
        for _ in 0..64 {
            input.push_str(" 00");
        }
        input.push('\n');

        let frame = first_frame(input.as_bytes());

        assert_eq!(frame.timestamp_ns, 239_482_000);
        assert_eq!(frame.channel, 4);
        assert_eq!(frame.id, 0x1c2);
        assert!(frame.is_fd);
        assert_eq!(frame.dlc, 15);
        assert_eq!(frame.len, 64);
    }

    #[test]
    fn relative_timestamps_are_accumulated() {
        let input = b"base hex timestamps relative\n\
                      0.010 1 100 d 1 AA\n\
                      0.005 1 101 d 1 BB\n";
        let mut reader = AscReader::new(Cursor::new(input));
        let mut frame = CanFrame::default();

        assert!(reader.next_frame_into(&mut frame).unwrap());
        assert_eq!(frame.timestamp_ns, 10_000_000);

        assert!(reader.next_frame_into(&mut frame).unwrap());
        assert_eq!(frame.timestamp_ns, 15_000_000);
    }

    #[test]
    fn skips_error_frames() {
        let frame = first_frame(
            b"base hex timestamps absolute\n\
              0.030500 1 ErrorFrame\n\
              0.040000 1 100 d 1 AA\n",
        );

        assert_eq!(frame.timestamp_ns, 40_000_000);
        assert_eq!(frame.id, 0x100);
        assert_eq!(frame.len, 1);
    }
}
