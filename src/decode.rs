use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use can_dbc::{ByteOrder, Dbc, MessageId, ValueType};
use flate2::read::MultiGzDecoder;
use rayon::prelude::*;
use zip::ZipArchive;

use crate::error::{Error, Result};
use crate::frame::{CanFrame, CanFrameSource};
use crate::readers::asc::AscReader;
use crate::readers::blf::BlfReader;
use crate::readers::trc::TrcReader;

pub const ENVELOPE_THRESHOLD_NS: u64 = 5 * 60 * 60 * 1_000_000_000;
const MINUTE_NS: u64 = 60 * 1_000_000_000;
const HOUR_NS: u64 = 60 * MINUTE_NS;

#[derive(Clone)]
pub struct SignalDef {
    pub name: String,
    pub unit: String,
    pub start_bit: u64,
    pub size: u64,
    pub byte_order: ByteOrder,
    pub value_type: ValueType,
    pub factor: f64,
    pub offset: f64,
}

#[derive(Clone)]
pub struct SignalGroup {
    pub message_name: String,
    pub signal_indices: Vec<usize>,
}

#[derive(Clone, Default)]
pub struct SignalCatalog {
    pub signals: Vec<SignalDef>,
    pub groups: Vec<SignalGroup>,
    pub by_message: HashMap<MessageId, Vec<usize>>,
}

impl SignalCatalog {
    pub fn from_dbc(dbc: &Dbc) -> Self {
        let mut catalog = Self::default();

        for message in &dbc.messages {
            let mut indices = Vec::new();

            for signal in &message.signals {
                let index = catalog.signals.len();
                catalog.signals.push(SignalDef {
                    name: signal.name.clone(),
                    unit: signal.unit.clone(),
                    start_bit: signal.start_bit,
                    size: signal.size,
                    byte_order: signal.byte_order,
                    value_type: signal.value_type,
                    factor: signal.factor,
                    offset: signal.offset,
                });
                indices.push(index);
                catalog
                    .by_message
                    .entry(message.id)
                    .or_default()
                    .push(index);
            }

            if !indices.is_empty() {
                catalog.groups.push(SignalGroup {
                    message_name: message.name.clone(),
                    signal_indices: indices,
                });
            }
        }

        catalog
    }

    pub fn physical_value(&self, frame: &CanFrame, index: usize) -> Option<f64> {
        let signal = self.signals.get(index)?;
        let raw = extract_raw(frame, signal)?;
        let numeric = if signal.value_type == ValueType::Signed {
            raw as i64 as f64
        } else {
            raw as f64
        };
        Some(numeric * signal.factor + signal.offset)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartMode {
    Raw,
    Envelope,
    Candle,
}

#[derive(Clone)]
pub struct ChartPoint {
    pub timestamp_ns: u64,
    pub time: String,
    pub has_date: bool,
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub count: u64,
}

#[derive(Clone)]
pub struct SignalSeries {
    pub signal_index: usize,
    pub points: Vec<ChartPoint>,
}

#[derive(Clone, Default)]
pub struct FileScan {
    pub start_ns: Option<u64>,
    pub end_ns: Option<u64>,
    pub raw: Vec<SignalSeries>,
    pub envelope: Vec<SignalSeries>,
    pub hourly: Vec<SignalSeries>,
}

pub struct ScanResult {
    pub raw: Vec<SignalSeries>,
    pub envelope: Vec<SignalSeries>,
    pub hourly: Vec<SignalSeries>,
    pub start_ns: Option<u64>,
    pub end_ns: Option<u64>,
}

#[derive(Clone, Default)]
struct MinuteBucket {
    min_value: f64,
    max_value: f64,
    sum: f64,
    count: u64,
    has_date: bool,
}

impl MinuteBucket {
    fn update(&mut self, value: f64, min: f64, max: f64, count: u64, has_date: bool) {
        if self.count == 0 {
            self.min_value = min;
            self.max_value = max;
            self.has_date = has_date;
        } else {
            self.min_value = self.min_value.min(min);
            self.max_value = self.max_value.max(max);
        }
        self.sum += value * count as f64;
        self.count += count;
    }

    fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / self.count as f64
        }
    }
}

pub fn scan_logs(
    paths: &[PathBuf],
    catalog: &SignalCatalog,
    selected: &[usize],
) -> Result<ScanResult> {
    let scans = paths
        .par_iter()
        .map(|path| scan_log_path(path, catalog, selected))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    Ok(merge_scans(scans))
}

fn scan_log_path(
    path: &Path,
    catalog: &SignalCatalog,
    selected: &[usize],
) -> Result<Vec<FileScan>> {
    let mut selected_mask = vec![false; catalog.signals.len()];
    for &index in selected {
        if let Some(slot) = selected_mask.get_mut(index) {
            *slot = true;
        }
    }

    match extension(path).as_str() {
        "gz" => scan_gzip(path, &selected_mask, catalog),
        "zip" => scan_zip(path, &selected_mask, catalog),
        _ => {
            let mut reader = open_reader(path)?;
            Ok(vec![scan_reader(reader.as_mut(), catalog, &selected_mask)?])
        }
    }
}

fn absolute_timestamp(relative_ns: u64, start_time_ns: Option<i64>) -> Result<(u64, bool)> {
    let Some(start_time_ns) = start_time_ns else {
        return Ok((relative_ns, false));
    };
    let timestamp_ns = i128::from(start_time_ns) + i128::from(relative_ns);
    let timestamp_ns =
        u64::try_from(timestamp_ns).map_err(|_| unsupported_log("日志起始时间超出可表示范围"))?;
    Ok((timestamp_ns, true))
}

fn scan_reader(
    reader: &mut dyn CanFrameSource,
    catalog: &SignalCatalog,
    selected_mask: &[bool],
) -> Result<FileScan> {
    let signal_count = selected_mask.len();
    let mut raw_points: Vec<Vec<(u64, f64, bool)>> =
        (0..signal_count).map(|_| Vec::new()).collect();
    let mut minute_buckets: Vec<BTreeMap<u64, MinuteBucket>> =
        (0..signal_count).map(|_| BTreeMap::new()).collect();
    let mut hour_buckets: Vec<BTreeMap<u64, MinuteBucket>> =
        (0..signal_count).map(|_| BTreeMap::new()).collect();

    let mut first_ns = None;
    let mut last_ns = None;
    let mut frame = CanFrame::default();
    let mut start_time_ns = None;
    let mut start_time_loaded = false;

    while reader.next_frame_into(&mut frame)? {
        if !start_time_loaded {
            start_time_ns = reader.start_time_ns();
            start_time_loaded = true;
        }
        let (timestamp_ns, has_date) = absolute_timestamp(frame.timestamp_ns, start_time_ns)?;
        first_ns.get_or_insert(timestamp_ns);
        last_ns = Some(timestamp_ns);

        if frame.is_error_frame || frame.is_rtr {
            continue;
        }

        let message_id = if frame.is_extended {
            MessageId::Extended(frame.id)
        } else {
            let Ok(id) = u16::try_from(frame.id) else {
                continue;
            };
            MessageId::Standard(id)
        };

        let Some(indices) = catalog.by_message.get(&message_id) else {
            continue;
        };

        for &index in indices {
            if !selected_mask[index] {
                continue;
            }

            let Some(value) = catalog.physical_value(&frame, index) else {
                continue;
            };

            raw_points[index].push((timestamp_ns, value, has_date));

            let minute = timestamp_ns / MINUTE_NS;
            minute_buckets[index]
                .entry(minute)
                .or_default()
                .update(value, value, value, 1, has_date);

            let hour = timestamp_ns / HOUR_NS;
            hour_buckets[index]
                .entry(hour)
                .or_default()
                .update(value, value, value, 1, has_date);
        }
    }

    let mut scan = FileScan {
        start_ns: first_ns,
        end_ns: last_ns,
        raw: Vec::new(),
        envelope: Vec::new(),
        hourly: Vec::new(),
    };

    for (index, raw) in raw_points.into_iter().enumerate() {
        if !selected_mask[index] || raw.is_empty() {
            continue;
        }

        let points = raw
            .into_iter()
            .map(|(timestamp_ns, value, has_date)| ChartPoint {
                timestamp_ns,
                time: String::new(),
                has_date,
                value,
                min: value,
                max: value,
                count: 1,
            })
            .collect();

        scan.raw.push(SignalSeries {
            signal_index: index,
            points,
        });
    }

    for (index, buckets) in minute_buckets.into_iter().enumerate() {
        if !selected_mask[index] || buckets.is_empty() {
            continue;
        }

        let points = buckets
            .into_iter()
            .map(|(minute, bucket)| {
                let timestamp_ns = minute * MINUTE_NS;
                ChartPoint {
                    timestamp_ns,
                    time: String::new(),
                    has_date: bucket.has_date,
                    value: bucket.mean(),
                    min: bucket.min_value,
                    max: bucket.max_value,
                    count: bucket.count,
                }
            })
            .collect();

        scan.envelope.push(SignalSeries {
            signal_index: index,
            points,
        });
    }

    for (index, buckets) in hour_buckets.into_iter().enumerate() {
        if !selected_mask[index] || buckets.is_empty() {
            continue;
        }

        let points = buckets
            .into_iter()
            .map(|(hour, bucket)| {
                let timestamp_ns = hour * HOUR_NS;
                ChartPoint {
                    timestamp_ns,
                    time: String::new(),
                    has_date: bucket.has_date,
                    value: bucket.mean(),
                    min: bucket.min_value,
                    max: bucket.max_value,
                    count: bucket.count,
                }
            })
            .collect();

        scan.hourly.push(SignalSeries {
            signal_index: index,
            points,
        });
    }

    Ok(scan)
}

fn merge_scans(mut scans: Vec<FileScan>) -> ScanResult {
    scans.retain(|scan| scan.start_ns.is_some() && scan.end_ns.is_some());
    scans.sort_by_key(|scan| scan.start_ns.unwrap_or(u64::MAX));

    let start_ns = scans.first().and_then(|scan| scan.start_ns);
    let end_ns = scans.last().and_then(|scan| scan.end_ns);
    let raw = merge_raw(scans.clone());
    let envelope = merge_envelope(scans.clone());
    let hourly = merge_buckets(scans, |scan| scan.hourly, HOUR_NS);

    ScanResult {
        raw,
        envelope,
        hourly,
        start_ns,
        end_ns,
    }
}

fn merge_raw(scans: Vec<FileScan>) -> Vec<SignalSeries> {
    let mut points: HashMap<usize, Vec<ChartPoint>> = HashMap::new();

    for scan in scans {
        for series in scan.raw {
            points
                .entry(series.signal_index)
                .or_default()
                .extend(series.points);
        }
    }

    let mut series = points
        .into_iter()
        .map(|(signal_index, points)| SignalSeries {
            signal_index,
            points,
        })
        .collect::<Vec<_>>();
    series.sort_by_key(|series| series.signal_index);
    series
}

fn merge_envelope(scans: Vec<FileScan>) -> Vec<SignalSeries> {
    merge_buckets(scans, |scan| scan.envelope, MINUTE_NS)
}

fn merge_buckets(
    scans: Vec<FileScan>,
    series_of: impl Fn(FileScan) -> Vec<SignalSeries>,
    bucket_ns: u64,
) -> Vec<SignalSeries> {
    let mut buckets: HashMap<usize, BTreeMap<u64, MinuteBucket>> = HashMap::new();

    for scan in scans {
        for series in series_of(scan) {
            let target = buckets.entry(series.signal_index).or_default();
            for point in series.points {
                let bucket = target.entry(point.timestamp_ns / bucket_ns).or_default();
                bucket.update(
                    point.value,
                    point.min,
                    point.max,
                    point.count,
                    point.has_date,
                );
            }
        }
    }

    let mut series = buckets
        .into_iter()
        .map(|(signal_index, buckets)| {
            let points = buckets
                .into_iter()
                .map(|(bucket_index, bucket)| {
                    let timestamp_ns = bucket_index * bucket_ns;
                    ChartPoint {
                        timestamp_ns,
                        time: String::new(),
                        has_date: bucket.has_date,
                        value: bucket.mean(),
                        min: bucket.min_value,
                        max: bucket.max_value,
                        count: bucket.count,
                    }
                })
                .collect();
            SignalSeries {
                signal_index,
                points,
            }
        })
        .collect::<Vec<_>>();
    series.sort_by_key(|series| series.signal_index);
    series
}

fn scan_gzip(
    path: &Path,
    selected_mask: &[bool],
    catalog: &SignalCatalog,
) -> Result<Vec<FileScan>> {
    match extension(&path.with_extension("")).as_str() {
        "asc" => {
            let mut reader = AscReader::new(open_gzip(path)?);
            Ok(vec![scan_reader(&mut reader, catalog, selected_mask)?])
        }
        "trc" => {
            let mut reader = TrcReader::new(open_gzip(path)?);
            Ok(vec![scan_reader(&mut reader, catalog, selected_mask)?])
        }
        "blf" => {
            let mut reader = BlfReader::new(open_gzip(path)?)?;
            Ok(vec![scan_reader(&mut reader, catalog, selected_mask)?])
        }
        _ => Err(unsupported_log(
            "gzip 文件名应以 .asc.gz / .trc.gz / .blf.gz 结尾",
        )),
    }
}

fn open_gzip(path: &Path) -> io::Result<BufReader<MultiGzDecoder<BufReader<File>>>> {
    Ok(BufReader::new(MultiGzDecoder::new(BufReader::new(
        File::open(path)?,
    ))))
}

fn scan_zip(path: &Path, selected_mask: &[bool], catalog: &SignalCatalog) -> Result<Vec<FileScan>> {
    let mut archive = ZipArchive::new(File::open(path)?).map_err(zip_error)?;
    let mut scans = Vec::new();

    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_error)?;
        if entry.is_dir() {
            continue;
        }

        let name = entry.name().map_err(zip_error)?.into_owned();
        if name.starts_with("__MACOSX/") {
            continue;
        }

        match extension(Path::new(&name)).as_str() {
            "asc" => {
                let mut reader = AscReader::new(BufReader::new(entry));
                scans.push(scan_reader(&mut reader, catalog, selected_mask)?);
            }
            "trc" => {
                let mut reader = TrcReader::new(BufReader::new(entry));
                scans.push(scan_reader(&mut reader, catalog, selected_mask)?);
            }
            "blf" => {
                let mut reader = BlfReader::new(BufReader::new(entry))?;
                scans.push(scan_reader(&mut reader, catalog, selected_mask)?);
            }
            _ => {}
        }
    }

    if scans.is_empty() {
        return Err(unsupported_log(
            "ZIP 中没有可读取的 .asc / .trc / .blf 日志",
        ));
    }

    Ok(scans)
}

fn zip_error(error: zip::result::ZipError) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, error))
}

fn unsupported_log(message: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, message))
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn open_reader(path: &Path) -> Result<Box<dyn CanFrameSource>> {
    match extension(path).as_str() {
        "asc" => Ok(Box::new(AscReader::open(path)?)),
        "trc" => Ok(Box::new(TrcReader::open(path)?)),
        "blf" => Ok(Box::new(BlfReader::open(path)?)),
        _ => Err(unsupported_log("不支持的日志格式")),
    }
}

fn extract_raw(frame: &CanFrame, signal: &SignalDef) -> Option<u64> {
    let start = usize::try_from(signal.start_bit).ok()?;
    let len = usize::try_from(signal.size).ok()?;
    if len == 0 || len > 64 {
        return None;
    }

    let data = frame.payload();
    let mut raw = 0u64;

    match signal.byte_order {
        ByteOrder::LittleEndian => {
            for index in 0..len {
                raw |= bit(data, start + index)? << index;
            }
        }
        ByteOrder::BigEndian => {
            let mut pos = start;
            for _ in 0..len {
                raw = (raw << 1) | bit(data, pos)?;
                pos = if pos % 8 == 0 { pos + 15 } else { pos - 1 };
            }
        }
    }

    if signal.value_type == ValueType::Signed && len < 64 {
        let sign_bit = 1u64 << (len - 1);
        if raw & sign_bit != 0 {
            raw |= !((1u64 << len) - 1);
        }
    }

    Some(raw)
}

fn bit(data: &[u8], pos: usize) -> Option<u64> {
    Some(u64::from((data.get(pos / 8)? >> (pos % 8)) & 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_esp_vehicle_speed() {
        let signal = SignalDef {
            name: "EspVehSpd".into(),
            unit: "km/h".into(),
            start_bit: 71,
            size: 13,
            byte_order: ByteOrder::BigEndian,
            value_type: ValueType::Unsigned,
            factor: 0.05625,
            offset: 0.0,
        };

        let mut frame = CanFrame {
            len: 10,
            ..Default::default()
        };
        frame.data[8] = 0x04;
        frame.data[9] = 0x20;

        let raw = extract_raw(&frame, &signal).unwrap();
        assert_eq!(raw, 132);

        let value = raw as f64 * signal.factor + signal.offset;
        assert!((value - 7.425).abs() < 1e-9);
    }

    #[test]
    fn keeps_raw_and_envelope_series() {
        let point = ChartPoint {
            timestamp_ns: 0,
            time: "00:00:00.000".into(),
            has_date: false,
            value: 10.0,
            min: 5.0,
            max: 15.0,
            count: 2,
        };
        let scans = vec![FileScan {
            start_ns: Some(0),
            end_ns: Some(1),
            raw: vec![SignalSeries {
                signal_index: 0,
                points: vec![point.clone()],
            }],
            envelope: vec![SignalSeries {
                signal_index: 0,
                points: vec![point],
            }],
            hourly: Vec::new(),
        }];

        let result = merge_scans(scans);
        assert_eq!(result.raw.len(), 1);
        assert_eq!(result.envelope.len(), 1);
    }

    #[test]
    fn merges_minute_buckets_with_weighted_mean() {
        let scans = vec![
            FileScan {
                start_ns: Some(0),
                end_ns: Some(1),
                raw: Vec::new(),
                envelope: vec![SignalSeries {
                    signal_index: 0,
                    points: vec![ChartPoint {
                        timestamp_ns: 0,
                        time: "00:00:00.000".into(),
                        has_date: false,
                        value: 10.0,
                        min: 5.0,
                        max: 15.0,
                        count: 2,
                    }],
                }],
                hourly: Vec::new(),
            },
            FileScan {
                start_ns: Some(2),
                end_ns: Some(3),
                raw: Vec::new(),
                envelope: vec![SignalSeries {
                    signal_index: 0,
                    points: vec![ChartPoint {
                        timestamp_ns: 0,
                        time: "00:00:00.000".into(),
                        has_date: false,
                        value: 20.0,
                        min: 18.0,
                        max: 22.0,
                        count: 1,
                    }],
                }],
                hourly: Vec::new(),
            },
        ];

        let series = merge_envelope(scans);
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].points.len(), 1);
        assert_eq!(series[0].points[0].min, 5.0);
        assert_eq!(series[0].points[0].max, 22.0);
        assert!((series[0].points[0].value - 40.0 / 3.0).abs() < 1e-9);
        assert_eq!(series[0].points[0].count, 3);
    }

    #[test]
    fn scans_gzip_and_multi_entry_zip_logs() {
        use std::io::Write;
        use std::time::{SystemTime, UNIX_EPOCH};

        use flate2::{Compression, write::GzEncoder};
        use zip::{ZipWriter, write::SimpleFileOptions};

        let directory = std::env::temp_dir().join(format!(
            "ican_read_zip_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();

        let mut catalog = SignalCatalog::default();
        catalog.signals.push(SignalDef {
            name: "Speed".into(),
            unit: String::new(),
            start_bit: 0,
            size: 8,
            byte_order: ByteOrder::LittleEndian,
            value_type: ValueType::Unsigned,
            factor: 1.0,
            offset: 0.0,
        });
        catalog
            .by_message
            .insert(MessageId::Standard(0x100), vec![0]);

        let header =
            "date Thu Dec 03 10:00:00 2026\nbase hex timestamps absolute\nBegin Triggerblock\n";
        let footer = "End Triggerblock\n";
        let asc = |timestamp: &str, value: u8| {
            format!("{header}{timestamp} 1 100 Rx d 8 {value:02X} 00 00 00 00 00 00 00\n{footer}")
        };

        let gzip_path = directory.join("a.asc.gz");
        let mut gzip = GzEncoder::new(File::create(&gzip_path).unwrap(), Compression::default());
        gzip.write_all(asc("0.000000", 10).as_bytes()).unwrap();
        gzip.write_all(asc("0.100000", 20).as_bytes()).unwrap();
        gzip.finish().unwrap();

        let zip_path = directory.join("b.zip");
        let mut zip = ZipWriter::new(File::create(&zip_path).unwrap());
        for (name, timestamp, value) in [
            ("b1.asc", "0.200000", 30),
            ("b2.asc", "0.300000", 40),
            ("b3.asc", "0.400000", 50),
            ("b4.asc", "0.500000", 60),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(asc(timestamp, value).as_bytes()).unwrap();
        }
        zip.finish().unwrap();

        let result = scan_logs(&[gzip_path, zip_path], &catalog, &[0]).unwrap();
        let start_ns =
            crate::time::parse_asc_date(b"date Thu Dec 03 10:00:00 2026").unwrap() as u64;
        assert_eq!(result.start_ns, Some(start_ns));
        assert_eq!(result.end_ns, Some(start_ns + 500_000_000));
        assert!(result.raw[0].points.iter().all(|point| point.has_date));
        assert_eq!(result.raw[0].points[0].timestamp_ns, start_ns);
        let values = result.raw[0]
            .points
            .iter()
            .map(|point| point.value)
            .collect::<Vec<_>>();
        assert_eq!(values, vec![10.0, 20.0, 30.0, 40.0, 50.0, 60.0]);

        let relative_path = directory.join("relative.asc");
        std::fs::write(
            &relative_path,
            "base hex timestamps absolute\n0.100000 1 100 Rx d 8 0A 00 00 00 00 00 00 00\n",
        )
        .unwrap();
        let relative = scan_logs(&[relative_path], &catalog, &[0]).unwrap();
        assert_eq!(relative.start_ns, Some(100_000_000));
        assert!(!relative.raw[0].points[0].has_date);

        std::fs::remove_dir_all(directory).unwrap();
    }
}
