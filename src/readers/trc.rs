use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::error::{Error, LogFormat, ParseErrorKind, ParseLocation, Result};
use crate::frame::{CanFrame, CanFrameSource};
use crate::time::parse_ole_datetime;

const FD_PAYLOAD_LEN: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Number,
    Time,
    Type,
    Bus,
    Id,
    Direction,
    Reserved,
    Vcid,
    Sdt,
    Af,
    Rrs,
    Sec,
    Length,
    Dlc,
    Data,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct ColumnLayout {
    cols: [Column; 16],
    len: u8,
}

impl ColumnLayout {
    fn new() -> Self {
        Self {
            cols: [Column::Other; 16],
            len: 0,
        }
    }

    fn push(&mut self, col: Column) -> Option<()> {
        let index = self.len as usize;
        if index >= self.cols.len() {
            return None;
        }
        self.cols[index] = col;
        self.len += 1;
        Some(())
    }

    fn iter(&self) -> impl Iterator<Item = Column> + '_ {
        self.cols[..self.len as usize].iter().copied()
    }
}

pub struct TrcReader<R> {
    reader: R,
    line: Vec<u8>,
    line_no: u64,
    columns: Option<ColumnLayout>,
    start_time_ns: Option<i64>,
}

impl TrcReader<BufReader<File>> {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::new(BufReader::new(File::open(path)?)))
    }
}

impl<R: BufRead> TrcReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::with_capacity(256),
            line_no: 0,
            columns: None,
            start_time_ns: None,
        }
    }
}

impl<R: BufRead> CanFrameSource for TrcReader<R> {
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
            if line.is_empty() {
                continue;
            }

            if line[0] == b';' {
                if let Some(value) = line.strip_prefix(b";$STARTTIME=") {
                    self.start_time_ns = std::str::from_utf8(trim_ascii(value))
                        .ok()
                        .and_then(parse_ole_datetime);
                }
                if let Some(layout) = parse_header(line, self.line_no)? {
                    self.columns = Some(layout);
                }
                continue;
            }

            let frame = match self.columns {
                Some(layout) => parse_modern(line, layout, self.line_no)?,
                None => parse_legacy(line, self.line_no)?,
            };

            if let Some(frame) = frame {
                *out = frame;
                return Ok(true);
            }
        }
    }
}

fn parse_header(line: &[u8], line_no: u64) -> Result<Option<ColumnLayout>> {
    let Some(rest) = line.strip_prefix(b";") else {
        return Ok(None);
    };

    let body = trim_ascii(rest);
    let Some(eq) = body.iter().position(|&b| b == b'=') else {
        return Ok(None);
    };

    if trim_ascii(&body[..eq]) != b"$COLUMNS" {
        return Ok(None);
    }

    let columns = parse_columns(trim_ascii(&body[eq + 1..]))
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;

    Ok(Some(columns))
}

fn parse_columns(value: &[u8]) -> Option<ColumnLayout> {
    let mut layout = ColumnLayout::new();
    let mut has_data = false;

    for part in value.split(|&b| b == b',') {
        let token = trim_ascii(part);
        let code = *token.first()?;

        let column = match code {
            b'N' => Column::Number,
            b'O' => Column::Time,
            b'T' => Column::Type,
            b'B' => Column::Bus,
            b'I' => Column::Id,
            b'd' => Column::Direction,
            b'R' => Column::Reserved,
            b'V' => Column::Vcid,
            b'S' => Column::Sdt,
            b'A' => Column::Af,
            b'r' => Column::Rrs,
            b's' => Column::Sec,
            b'l' => Column::Length,
            b'L' => Column::Dlc,
            b'D' => {
                has_data = true;
                Column::Data
            }
            _ => Column::Other,
        };

        layout.push(column)?;
    }

    has_data.then_some(layout)
}

fn parse_modern(line: &[u8], layout: ColumnLayout, line_no: u64) -> Result<Option<CanFrame>> {
    let mut tokens = Tokens::new(line);
    let mut parsed = Parsed::new();

    for column in layout.iter() {
        if column == Column::Data {
            break;
        }

        let token = tokens
            .next()
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;

        match column {
            Column::Number => {
                parse_index(token)
                    .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;
            }
            Column::Time => parsed.time = Some(token),
            Column::Type => {
                parsed.typ = Some(token);
                if !is_supported_type(token) {
                    return Ok(None);
                }
            }
            Column::Bus => parsed.bus = Some(token),
            Column::Id => parsed.id = Some(token),
            Column::Length => parsed.length = Some(token),
            Column::Dlc => parsed.dlc = Some(token),
            _ => {}
        }
    }

    let typ = parsed
        .typ
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;

    let time = parsed
        .time
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidTimestamp))?;
    let timestamp_ns =
        parse_time_ns(time).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidTimestamp))?;

    let id_token = parsed
        .id
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidId))?;
    let (id, is_extended) =
        parse_id(id_token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidId))?;

    let channel = parse_channel(parsed.bus, line_no)?;
    let is_rtr = typ == b"RR";
    let is_fd = matches!(typ, b"FD" | b"FB" | b"FE" | b"BI");

    let actual_len = parse_actual_len(&parsed, line_no)?;

    let dlc = if let Some(token) = parsed.dlc {
        let value =
            parse_u64(token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))?;
        if value > 15 {
            return Err(trc_error(line_no, ParseErrorKind::InvalidDlc));
        }
        value as u8
    } else {
        len_to_dlc(actual_len).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))?
    };

    if !is_fd && dlc > 8 {
        return Err(trc_error(line_no, ParseErrorKind::InvalidDlc));
    }

    let mut frame = CanFrame {
        timestamp_ns,
        channel,
        id,
        is_extended,
        is_rtr,
        is_error_frame: false,
        is_fd,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if !is_rtr {
        for slot in frame.data.iter_mut().take(actual_len as usize) {
            let token = tokens
                .next()
                .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidPayload))?;
            *slot = parse_hex_u8(token)
                .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidPayload))?;
        }
        frame.len = actual_len;
    }

    Ok(Some(frame))
}

fn parse_legacy(line: &[u8], line_no: u64) -> Result<Option<CanFrame>> {
    let mut tokens = Tokens::new(line);

    parse_index(
        tokens
            .next()
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?,
    )
    .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;

    let time = tokens
        .next()
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidTimestamp))?;
    let timestamp_ns =
        parse_time_ns(time).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidTimestamp))?;

    let first = tokens
        .next()
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::MalformedRecord))?;

    if first == b"Warng" || first == b"Error" {
        return Ok(None);
    }

    let (channel, id_token);

    if first == b"Rx" || first == b"Tx" {
        channel = 0;
        id_token = tokens
            .next()
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidId))?;
    } else {
        let mark = tokens.mark();
        let next = tokens.next();

        if next == Some(b"Rx") || next == Some(b"Tx") {
            channel = parse_channel(Some(first), line_no)?;
            id_token = tokens
                .next()
                .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidId))?;
        } else if next == Some(b"Warng") || next == Some(b"Error") {
            return Ok(None);
        } else {
            channel = 0;
            tokens.reset(mark);
            id_token = first;
        }
    }

    if id_token == b"Warng" || id_token == b"Error" || id_token == b"FFFFFFFF" {
        return Ok(None);
    }

    let (id, is_extended) =
        parse_id(id_token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidId))?;

    let mut dlc_token = tokens
        .next()
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))?;

    if dlc_token == b"-" {
        dlc_token = tokens
            .next()
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))?;
    }

    let dlc = parse_u64(dlc_token)
        .filter(|&value| value <= 8)
        .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))? as u8;

    let mut frame = CanFrame {
        timestamp_ns,
        channel,
        id,
        is_extended,
        is_rtr: false,
        is_error_frame: false,
        is_fd: false,
        dlc,
        len: 0,
        data: [0; 64],
    };

    if tokens.peek() == Some(b"RTR") {
        frame.is_rtr = true;
        return Ok(Some(frame));
    }

    for slot in frame.data.iter_mut().take(dlc as usize) {
        let token = tokens
            .next()
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidPayload))?;
        *slot = parse_hex_u8(token)
            .ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidPayload))?;
    }
    frame.len = dlc;

    Ok(Some(frame))
}

fn parse_actual_len(parsed: &Parsed<'_>, line_no: u64) -> Result<u8> {
    if let Some(token) = parsed.length {
        let value =
            parse_u64(token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidPayload))?;
        if value > 64 {
            return Err(trc_error(line_no, ParseErrorKind::InvalidPayload));
        }
        return Ok(value as u8);
    }

    if let Some(token) = parsed.dlc {
        let value =
            parse_u64(token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidDlc))?;
        if value > 15 {
            return Err(trc_error(line_no, ParseErrorKind::InvalidDlc));
        }
        return Ok(dlc_to_len(value as u8));
    }

    Ok(0)
}

fn parse_channel(token: Option<&[u8]>, line_no: u64) -> Result<u16> {
    let Some(token) = token else {
        return Ok(0);
    };

    if token == b"-" {
        return Ok(0);
    }

    let value =
        parse_u64(token).ok_or_else(|| trc_error(line_no, ParseErrorKind::InvalidChannel))?;
    if value > u16::MAX as u64 {
        return Err(trc_error(line_no, ParseErrorKind::InvalidChannel));
    }

    Ok(value.saturating_sub(1) as u16)
}

fn parse_time_ns(token: &[u8]) -> Option<u64> {
    let dot = token.iter().position(|&byte| byte == b'.');
    let (whole, fraction) = match dot {
        Some(index) => (&token[..index], Some(&token[index + 1..])),
        None => (token, None),
    };

    let milliseconds = parse_u64(whole)?;
    let mut nanoseconds = milliseconds.checked_mul(1_000_000)?;

    if let Some(fraction) = fraction {
        if fraction.is_empty() {
            return None;
        }

        let digits = fraction.len().min(6);
        let value = parse_u64(&fraction[..digits])?;
        let scale = 10u64.pow(digits as u32);
        nanoseconds = nanoseconds.checked_add(value.checked_mul(1_000_000)? / scale)?;
    }

    Some(nanoseconds)
}

fn parse_index(token: &[u8]) -> Option<u64> {
    let token = if token.ends_with(b")") {
        &token[..token.len() - 1]
    } else {
        token
    };
    parse_u64(token)
}

fn parse_id(token: &[u8]) -> Option<(u32, bool)> {
    let token = if token.len() >= 2 && token[..2].eq_ignore_ascii_case(b"0x") {
        &token[2..]
    } else {
        token
    };

    if token.is_empty() {
        return None;
    }

    let value = parse_hex(token)?;
    if value > 0x1fff_ffff {
        return None;
    }

    let is_extended = token.len() >= 8 || value > 0x7ff;
    Some((value, is_extended))
}

fn parse_hex_u8(token: &[u8]) -> Option<u8> {
    let value = parse_hex(token)?;
    (value <= u8::MAX as u32).then_some(value as u8)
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

fn parse_u64(token: &[u8]) -> Option<u64> {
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

fn dlc_to_len(dlc: u8) -> u8 {
    FD_PAYLOAD_LEN[(dlc & 0x0f) as usize]
}

fn len_to_dlc(len: u8) -> Option<u8> {
    FD_PAYLOAD_LEN
        .iter()
        .position(|&value| value == len)
        .map(|index| index as u8)
}

fn is_supported_type(token: &[u8]) -> bool {
    matches!(token, b"DT" | b"FD" | b"FB" | b"FE" | b"BI" | b"RR")
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &line[..end]
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }

    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }

    bytes
}

fn trc_error(line: u64, kind: ParseErrorKind) -> Error {
    Error::Parse {
        format: LogFormat::Trc,
        location: ParseLocation::Line(line),
        kind,
    }
}

struct Parsed<'a> {
    time: Option<&'a [u8]>,
    typ: Option<&'a [u8]>,
    bus: Option<&'a [u8]>,
    id: Option<&'a [u8]>,
    length: Option<&'a [u8]>,
    dlc: Option<&'a [u8]>,
}

impl<'a> Parsed<'a> {
    fn new() -> Self {
        Self {
            time: None,
            typ: None,
            bus: None,
            id: None,
            length: None,
            dlc: None,
        }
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
        let mark = self.mark();
        let token = self.next();
        self.reset(mark);
        token
    }

    fn mark(&self) -> usize {
        self.pos
    }

    fn reset(&mut self, mark: usize) {
        self.pos = mark;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn first_frame(input: &[u8]) -> CanFrame {
        let mut reader = TrcReader::new(Cursor::new(input));
        let mut frame = CanFrame::default();
        assert!(reader.next_frame_into(&mut frame).unwrap());
        frame
    }

    #[test]
    fn parses_version_21_data_frame() {
        let frame = first_frame(
            b";$FILEVERSION=2.1\n\
              ;$COLUMNS=N,O,T,B,I,d,R,L,D\n\
              1 1059.900 DT 1 0300 Rx - 7 00 00 00 00 04 00 00\n",
        );

        assert_eq!(frame.timestamp_ns, 1_059_900_000);
        assert_eq!(frame.channel, 0);
        assert_eq!(frame.id, 0x300);
        assert!(!frame.is_extended);
        assert!(!frame.is_rtr);
        assert!(!frame.is_fd);
        assert_eq!(frame.dlc, 7);
        assert_eq!(frame.len, 7);
        assert_eq!(frame.payload(), &[0, 0, 0, 0, 4, 0, 0][..]);
    }

    #[test]
    fn parses_version_20_can_fd_frame() {
        let frame = first_frame(
            b";$FILEVERSION=2.0\n\
              ;$COLUMNS=N,O,T,I,d,l,D\n\
              5 1334.416 FD 0500 Tx 12 01 02 03 04 05 06 07 08 09 0A 0B 0C\n",
        );

        assert_eq!(frame.id, 0x500);
        assert!(frame.is_fd);
        assert_eq!(frame.dlc, 9);
        assert_eq!(frame.len, 12);
        assert_eq!(
            frame.payload(),
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12][..]
        );
    }

    #[test]
    fn parses_legacy_version_13_frame() {
        let frame = first_frame(
            b";$FILEVERSION=1.3\n\
              1) 1059.900 1 Rx 0300 - 7 00 00 00 00 04 00 00\n",
        );

        assert_eq!(frame.timestamp_ns, 1_059_900_000);
        assert_eq!(frame.channel, 0);
        assert_eq!(frame.id, 0x300);
        assert_eq!(frame.dlc, 7);
        assert_eq!(frame.len, 7);
    }

    #[test]
    fn eight_digit_id_is_extended_even_when_numeric_value_is_small() {
        let frame = first_frame(
            b";$COLUMNS=N,O,T,B,I,d,R,L,D\n\
              1 1.000 DT 1 00000100 Rx - 1 AA\n",
        );

        assert_eq!(frame.id, 0x100);
        assert!(frame.is_extended);
    }

    #[test]
    fn skips_non_data_records() {
        let frame = first_frame(
            b";$COLUMNS=N,O,T,I,d,l,D\n\
              1 1.0 ER Rx 04 00 02 00 00\n\
              2 1.1 DT 0300 Rx 1 01\n",
        );

        assert_eq!(frame.id, 0x300);
        assert_eq!(frame.len, 1);
        assert_eq!(frame.payload(), &[1][..]);
    }
}
