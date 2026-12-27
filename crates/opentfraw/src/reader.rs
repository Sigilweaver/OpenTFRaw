use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use crate::error::{Error, Result};
use crate::error_log::ErrorEntry;
use crate::generic_data::{GenericDataHeader, GenericRecord, GenericValue};
use crate::header::FileHeader;
use crate::raw_file_info::RawFileInfo;
use crate::run_header::RunHeader;
use crate::scan_data::{
    read_flat_peaks_checked, read_scan_srm_v66, search_v63_transition, FlatScanIndex, Peak,
    PeakCountCheck, ScanDataPacket,
};
use crate::scan_event::{ScanEvent, ScanEventPreamble};
use crate::scan_index::ScanIndexEntry;
use crate::seq_row::SeqRow;

// Match the full on-disk event ID before using a shared product-ion channel.
// Returns the matched Q3_hi offset with Q1 so callers can read the rest of the
// transition record.
fn flatv66_event_transition(data: &[u8], event: u16, q3_hi: f64) -> Result<Option<(usize, f64)>> {
    for i in 24..data.len().saturating_sub(8) {
        let hi = crate::bytes::read_f64_le(data, i)?;
        if (hi - q3_hi).abs() < 0.002 {
            let lo = crate::bytes::read_f64_le(data, i - 8)?;
            if hi > lo && (hi - lo) < 0.1 {
                let id = crate::bytes::read_u32_le(data, i - 24)?;
                if id == u32::from(event) {
                    let q1 = crate::bytes::read_f64_le(data, i - 16)?;
                    if q1 > 10.0 && q1 < 3000.0 {
                        return Ok(Some((i, q1)));
                    }
                }
            }
        }
    }
    Ok(None)
}

// Collect every (event, Q1, CE) transition record in the method stream whose
// full u32 event ID is one of the indexed scan events. An ID above 65535 never
// matches an event it would alias under a u16 truncation.
fn flatv66_event_channels(data: &[u8], events: &HashMap<u16, f64>) -> Result<Vec<(u16, f64, f64)>> {
    let event_by_id: HashMap<u32, u16> = events.keys().map(|&e| (u32::from(e), e)).collect();
    let mut channels = Vec::new();
    for i in 24..data.len().saturating_sub(48) {
        let hi = crate::bytes::read_f64_le(data, i)?;
        let lo = crate::bytes::read_f64_le(data, i - 8)?;
        if hi > lo && (hi - lo) < 0.1 && (5.0..2000.0).contains(&hi) {
            let id = crate::bytes::read_u32_le(data, i - 24)?;
            if let Some(&ev) = event_by_id.get(&id) {
                let q1 = crate::bytes::read_f64_le(data, i - 16)?;
                if (10.0..3000.0).contains(&q1) {
                    let ce = crate::bytes::read_f64_le(data, i + 8)?;
                    if (0.0..500.0).contains(&ce) {
                        channels.push((ev, q1, ce));
                    }
                }
            }
        }
    }
    Ok(channels)
}

#[cfg(test)]
mod flatv66_event_tests {
    use super::flatv66_event_transition;

    fn transition(id: u32, q1: f64) -> Vec<u8> {
        let mut data = vec![0; 33];
        data[..4].copy_from_slice(&id.to_le_bytes());
        data[8..16].copy_from_slice(&q1.to_le_bytes());
        data[16..24].copy_from_slice(&513.32_f64.to_le_bytes());
        data[24..32].copy_from_slice(&513.34_f64.to_le_bytes());
        data
    }

    #[test]
    fn shared_product_uses_matching_event() {
        let mut data = transition(7, 357.213);
        data.extend(transition(6, 306.707));
        assert_eq!(
            flatv66_event_transition(&data, 6, 513.34)
                .unwrap()
                .map(|(_, q1)| q1),
            Some(306.707)
        );
    }

    #[test]
    fn oversized_event_does_not_alias_valid_event() {
        let mut data = transition(65542, 357.213);
        assert_eq!(
            flatv66_event_transition(&data, 6, 513.34)
                .unwrap()
                .map(|(_, q1)| q1),
            None
        );
        data.extend(transition(6, 306.707));
        assert_eq!(
            flatv66_event_transition(&data, 6, 513.34)
                .unwrap()
                .map(|(_, q1)| q1),
            Some(306.707)
        );
    }

    #[test]
    fn all_channels_pass_ignores_oversized_event_id() {
        use super::flatv66_event_channels;
        use std::collections::HashMap;
        // Records padded so the scan window (48 trailing bytes) covers them.
        let mut data = transition(65542, 357.213);
        data.extend_from_slice(&[0; 56]);
        let mut events = HashMap::new();
        events.insert(6u16, 513.34);
        assert!(flatv66_event_channels(&data, &events).unwrap().is_empty());

        let mut data = transition(6, 306.707);
        data.extend_from_slice(&[0; 56]);
        let found = flatv66_event_channels(&data, &events).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 6);
        assert_eq!(found[0].1, 306.707);
    }
}

/// Decode little-endian UTF-16 code units from `raw` up to the first NUL
/// (or the end). A trailing odd byte is ignored.
fn utf16_units_until_nul(raw: &[u8]) -> Vec<u16> {
    raw.as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect()
}

/// Low-level binary reading helpers.
pub(crate) struct BinaryReader<R> {
    inner: R,
    pos: u64,
    /// Cached total stream length, populated on first call to [`Self::length`]
    /// or [`Self::remaining`]. The underlying stream is never written to
    /// while parsing, so this is safe to cache for the reader's lifetime and
    /// avoids repeated end-of-stream seeks in allocation-size checks that can
    /// run once per record in a large loop.
    total_len: Option<u64>,
}

impl<R: Read + Seek> BinaryReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            pos: 0,
            total_len: None,
        }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    #[allow(dead_code)]
    pub(crate) fn position(&self) -> u64 {
        self.pos
    }

    pub fn seek_to(&mut self, offset: u64) -> Result<()> {
        self.inner.seek(SeekFrom::Start(offset))?;
        self.pos = offset;
        Ok(())
    }

    pub fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        // Guard against a crafted/corrupt file declaring an implausible
        // length-prefix: verify the bytes could actually exist in the
        // remaining input before allocating a buffer for them.
        self.check_count(n as u64, 1)?;
        let mut buf = vec![0u8; n];
        self.inner.read_exact(&mut buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::UnexpectedEof {
                    offset: self.pos,
                    needed: n,
                }
            } else {
                Error::Io(e)
            }
        })?;
        self.pos += n as u64;
        Ok(buf)
    }

    pub fn read_bytes_into(&mut self, buf: &mut [u8]) -> Result<()> {
        let n = buf.len();
        self.inner.read_exact(buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::UnexpectedEof {
                    offset: self.pos,
                    needed: n,
                }
            } else {
                Error::Io(e)
            }
        })?;
        self.pos += n as u64;
        Ok(())
    }

    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.inner.seek(SeekFrom::Current(n as i64))?;
        self.pos += n as u64;
        Ok(())
    }

    pub fn length(&mut self) -> Result<u64> {
        if let Some(len) = self.total_len {
            return Ok(len);
        }
        // Query and restore the *true* underlying position (not `self.pos`):
        // some callers construct a fresh `BinaryReader` over a source that
        // was already seeked to a nonzero offset, so `self.pos` (which starts
        // at 0 for every new reader) would not agree with where the
        // underlying stream actually is.
        let cur = self.inner.stream_position()?;
        let end = self.inner.seek(SeekFrom::End(0))?;
        self.inner.seek(SeekFrom::Start(cur))?;
        self.total_len = Some(end);
        Ok(end)
    }

    /// Bytes remaining between the stream's true current position and its end.
    pub(crate) fn remaining(&mut self) -> Result<u64> {
        let cur = self.inner.stream_position()?;
        let end = self.length()?;
        Ok(end.saturating_sub(cur))
    }

    /// Verify that `count` items of at least `min_item_bytes` bytes each
    /// could plausibly still be read from the stream, before any allocation
    /// proportional to `count` is attempted.
    ///
    /// Crafted or corrupt RAW files can declare implausible counts (a scan
    /// count derived from a bogus header field, a peak count with no
    /// relation to the file's actual size, etc). Without this check, code
    /// like `Vec::with_capacity(count)` would allocate memory proportional
    /// to an attacker-controlled value rather than to what the input could
    /// actually contain - a memory-exhaustion vector reachable before a
    /// single byte of the declared payload is read.
    pub(crate) fn check_count(&mut self, count: u64, min_item_bytes: u64) -> Result<()> {
        let remaining = self.remaining()?;
        let needed = count.saturating_mul(min_item_bytes.max(1));
        if needed > remaining {
            return Err(Error::AllocationTooLarge {
                offset: self.pos,
                requested: needed,
                available: remaining,
            });
        }
        Ok(())
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.read_bytes_into(&mut buf)?;
        Ok(buf[0])
    }

    pub fn read_u16(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_bytes_into(&mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    pub fn read_i16(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_bytes_into(&mut buf)?;
        Ok(i16::from_le_bytes(buf))
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        let mut buf = [0u8; 4];
        self.read_bytes_into(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub fn read_i32(&mut self) -> Result<i32> {
        let mut buf = [0u8; 4];
        self.read_bytes_into(&mut buf)?;
        Ok(i32::from_le_bytes(buf))
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read_bytes_into(&mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub fn read_f32(&mut self) -> Result<f32> {
        let mut buf = [0u8; 4];
        self.read_bytes_into(&mut buf)?;
        Ok(f32::from_le_bytes(buf))
    }

    pub fn read_f64(&mut self) -> Result<f64> {
        let mut buf = [0u8; 8];
        self.read_bytes_into(&mut buf)?;
        Ok(f64::from_le_bytes(buf))
    }

    pub fn read_i8(&mut self) -> Result<i8> {
        let mut buf = [0u8; 1];
        self.read_bytes_into(&mut buf)?;
        Ok(buf[0] as i8)
    }

    /// Read a fixed-width UTF-16-LE string of `byte_len` bytes, stripping null padding.
    pub fn read_utf16_fixed(&mut self, byte_len: usize) -> Result<String> {
        let pos = self.pos;
        let raw = self.read_bytes(byte_len)?;
        if !byte_len.is_multiple_of(2) {
            return Err(Error::InvalidUtf16(pos));
        }
        String::from_utf16(&utf16_units_until_nul(&raw)).map_err(|_| Error::InvalidUtf16(pos))
    }

    /// Like [`Self::read_utf16_fixed`], but replaces invalid UTF-16 (e.g.
    /// unpaired surrogates) with U+FFFD instead of failing. Used for
    /// free-text values such as trailer strings, where one bad character
    /// should not make the whole file unreadable.
    pub fn read_utf16_fixed_lossy(&mut self, byte_len: usize) -> Result<String> {
        let pos = self.pos;
        let raw = self.read_bytes(byte_len)?;
        if !byte_len.is_multiple_of(2) {
            return Err(Error::InvalidUtf16(pos));
        }
        Ok(String::from_utf16_lossy(&utf16_units_until_nul(&raw)))
    }

    /// Read a PascalStringWin32: UInt32 char count, then that many UTF-16-LE code units.
    pub fn read_pascal_string(&mut self) -> Result<String> {
        let pos = self.pos;
        let char_count = self.read_u32()? as usize;
        if char_count == 0 {
            return Ok(String::new());
        }
        let byte_len = char_count.checked_mul(2).ok_or(Error::InvalidUtf16(pos))?;
        let raw = self.read_bytes(byte_len)?;
        String::from_utf16(&utf16_units_until_nul(&raw)).map_err(|_| Error::InvalidUtf16(pos))
    }

    /// Read a Windows FILETIME and return Unix timestamp as f64 seconds.
    pub fn read_windows_filetime(&mut self) -> Result<f64> {
        let ft = self.read_u64()?;
        if ft == 0 {
            return Ok(0.0);
        }
        Ok((ft as f64 / 10_000_000.0) - 11_644_473_600.0)
    }
}

/// The records on the acquisition's time axis: the longest run of
/// consecutive records whose times never decrease.
///
/// Most files hold one such run. Some hold extra records whose times restart
/// from zero partway through the log: a block of records written before the
/// acquisition on an earlier clock (seen on Orbitrap Fusion and Fusion Lumos
/// files), or a single trailing record with time zero (seen on a TSQ Quantum
/// file). Those records stay in the log but are not matched to scans.
fn status_log_time_axis(records: &[StatusLogRecord]) -> std::ops::Range<usize> {
    let mut best = 0..0;
    let mut start = 0;
    for i in 1..=records.len() {
        if i == records.len() || records[i].time < records[i - 1].time {
            if i - start > best.len() {
                best = start..i;
            }
            start = i;
        }
    }
    best
}

/// The last record of `axis` (non-decreasing times) written at or before
/// `rt` minutes.
fn status_log_at(axis: &[StatusLogRecord], rt: f64) -> Option<&StatusLogRecord> {
    // Record times are stored as f32: compare at that precision so a record
    // written at the scan's own start time counts as at or before it.
    let rt = rt as f32;
    let n = axis.partition_point(|rec| rec.time <= rt);
    n.checked_sub(1).map(|i| &axis[i])
}

/// Number of PascalStringWin32 fields in the InstID block: two model
/// strings, serial number, software version and four tags.
const INST_ID_STRINGS: usize = 8;

/// Decode the instrument status log of the MS controller.
///
/// Layout (`docs/docs/format/08-logs.md`): the InstID block directly follows
/// the RunHeader, the status-log GenericDataHeader directly follows InstID,
/// and the header ends exactly at the run header's `inst_log_addr`, which is
/// where the records start. Each record is a Float32 time (minutes) followed
/// by the header's fields; the records end exactly at `error_log_addr`. Both
/// boundaries are checked so a layout this decoder does not understand is
/// reported instead of producing misaligned values.
fn read_status_log<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    run_header_end: u64,
    inst_log_addr: u64,
    n_records: u32,
    error_log_addr: u64,
) -> std::result::Result<(GenericDataHeader, Vec<StatusLogRecord>), String> {
    let header = (|| -> Result<Option<GenericDataHeader>> {
        r.seek_to(run_header_end)?;
        r.skip(12)?;
        for _ in 0..INST_ID_STRINGS {
            r.read_pascal_string()?;
        }
        GenericDataHeader::try_read(r)
    })()
    .map_err(|e| format!("status-log header after the instrument ID block: {e}"))?
    .ok_or_else(|| {
        format!(
            "no status-log header after the instrument ID block at {:#x}",
            r.position()
        )
    })?;
    if r.position() != inst_log_addr {
        return Err(format!(
            "status-log header ends at {:#x}, but the run header puts the records at {:#x}",
            r.position(),
            inst_log_addr
        ));
    }
    let record_size = 4 + header.fixed_record_size() as u64;
    let records = (|| -> Result<Vec<StatusLogRecord>> {
        r.check_count(n_records as u64, record_size)?;
        let mut records = Vec::with_capacity(n_records as usize);
        for _ in 0..n_records {
            let time = r.read_f32()?;
            let record = GenericRecord::read(r, &header)?;
            records.push(StatusLogRecord { time, record });
        }
        Ok(records)
    })()
    .map_err(|e| format!("status-log records at {inst_log_addr:#x}: {e}"))?;
    if r.position() != error_log_addr {
        return Err(format!(
            "{n_records} status-log records of {record_size} bytes end at {:#x}, \
             but the error log starts at {:#x}",
            r.position(),
            error_log_addr
        ));
    }
    if let Some(rec) = records.iter().find(|rec| !rec.time.is_finite()) {
        return Err(format!("status-log time is not finite: {}", rec.time));
    }
    Ok((header, records))
}

/// Model strings from the InstID block that follows the MS controller's
/// RunHeader (`docs/docs/format/03-raw-file-info.md` section 11), most
/// specific first: `model[2]` always names the model, while `model[1]` is
/// sometimes empty or a longer label.
fn read_inst_id_models<R: Read + Seek>(r: &mut BinaryReader<R>, addr: u64) -> Result<Vec<String>> {
    // Model names are short; a larger count means this is not an InstID block.
    const MAX_MODEL_CHARS: u32 = 256;
    r.seek_to(addr)?;
    for _ in 0..3 {
        r.read_u32()?;
    }
    let mut models = Vec::with_capacity(2);
    for _ in 0..2 {
        let start = r.position();
        if r.read_u32()? > MAX_MODEL_CHARS {
            return Ok(Vec::new());
        }
        r.seek_to(start)?;
        models.push(r.read_pascal_string()?);
    }
    models.reverse();
    Ok(models)
}

/// Compute the number of scans from the run header's declared first/last
/// scan numbers.
///
/// Both inputs are untrusted u32 values read straight from the file, so
/// `last_scan - first_scan` can be as large as `u32::MAX` (e.g.
/// `first_scan == 0`, `last_scan == u32::MAX`); the `+ 1` therefore
/// saturates rather than wrapping or panicking. Any resulting oversized
/// value is caught by `BinaryReader::check_count` before it can drive an
/// allocation.
fn compute_num_scans(first_scan: u32, last_scan: u32) -> u32 {
    if last_scan >= first_scan {
        (last_scan - first_scan).saturating_add(1)
    } else {
        0
    }
}

/// Convert a 1-based scan number to a `scan_index` array offset, or `None`
/// if `scan_number` is below `first_scan_number` (a plain subtraction here
/// would underflow rather than simply being "out of range" - both
/// `scan_number` and `first_scan_number` can be arbitrary/untrusted values).
fn scan_number_to_index(scan_number: u32, first_scan_number: u32) -> Option<usize> {
    scan_number
        .checked_sub(first_scan_number)
        .map(|v| v as usize)
}

/// A parsed Thermo Fisher RAW file.
#[non_exhaustive]
pub struct RawFileReader {
    pub header: FileHeader,
    pub seq_row: SeqRow,
    pub raw_file_info: RawFileInfo,
    pub run_header: RunHeader,
    pub scan_index: Vec<ScanIndexEntry>,
    pub scan_events: Vec<ScanEvent>,
    pub scan_parameters_header: GenericDataHeader,
    pub scan_parameters: Vec<GenericRecord>,
    pub error_log: Vec<ErrorEntry>,
    /// Field layout of the instrument status log.
    pub inst_log_header: GenericDataHeader,
    /// Instrument status-log records in file order.
    pub inst_log: Vec<StatusLogRecord>,
    /// The records of `inst_log` on the acquisition's time axis (times never
    /// decrease within it); only these are matched to scans. Records outside
    /// it belong to another clock, such as a block written before the
    /// acquisition started.
    pub inst_log_time_axis: std::ops::Range<usize>,
    /// Why the status log could not be decoded, or `None` when it was decoded
    /// (possibly with zero records). When set, `inst_log` is empty and every
    /// status-log accessor returns `None`.
    pub status_log_error: Option<String>,
    /// Raw file version from the header.
    pub version: u32,
    /// Number of scans.
    pub num_scans: u32,
    /// Data stream base address (for computing absolute scan offsets).
    pub data_addr: u64,
    /// True for the flat SRM formats. See the scan format for other layouts.
    pub flat_peaks: bool,
    /// Detected scan-data encoding (the format used by [`Self::read_scan_peaks`]).
    pub scan_format: crate::scan_format::ScanDataFormat,
    /// Scan events of a v63 flat-peak file for which open found no Q1/Q3
    /// transition: the event's first scan had no readable peaks, or its first
    /// m/z matched no transition record. Such an event has no precursor m/z,
    /// product windows or collision energy. 0 for every other format.
    pub v63_transition_events_skipped: usize,
    /// Number of flat-peak decodes since open whose peak count was
    /// recovered; see [`Self::peak_counts_recovered`].
    peak_counts_recovered: std::sync::atomic::AtomicUsize,
    /// Number of flat-peak decodes since open whose peak count is
    /// unverified; see [`Self::peak_counts_unverified`].
    peak_counts_unverified: std::sync::atomic::AtomicUsize,
    /// Detected device family (informational).
    pub device_family: crate::device::DeviceFamily,
    /// Canonical instrument model name if one was detected in the file's
    /// metadata region (e.g. `"Orbitrap Fusion Lumos"`). `None` means only
    /// the coarse family could be inferred.
    pub instrument_model: Option<&'static str>,
    /// For SRM (flat-peak) files: maps scan_event index → Q1 precursor mass (m/z).
    ///
    /// Populated at open time by scanning the method/transition table stored
    /// in the pre-scan-data header region. Empty for non-SRM instruments.
    pub srm_q1_by_event: HashMap<u16, f64>,
    /// For SRM (flat-peak) files: maps scan_event index → Q3 isolation window pairs (lo, hi) in m/z.
    ///
    /// Populated at open time by reading the Q3 window table from the first scan record
    /// of each unique scan event class. Empty for non-SRM instruments.
    pub srm_q3_windows: HashMap<u16, Vec<(f32, f32)>>,
    /// For SRM (flat-peak) files: maps scan_event index → collision energy (eV).
    ///
    /// Populated from the transition table at open time for v63 and v66 files.
    pub srm_ce_by_event: HashMap<u16, f64>,
    /// For SRM (flat-peak) files: maps scan_event index → list of collision energies (eV) across all channels.
    pub srm_ces_by_event: HashMap<u16, Vec<f64>>,
    /// For SRM (flat-peak) files: maps scan_event index → method configured dwell time (ms).
    pub srm_dwell_by_event: HashMap<u16, f64>,
    /// For SRM (flat-peak) files: maps scan_event index → RF lens / tube lens voltage (V).
    pub srm_rf_lens_by_event: HashMap<u16, f64>,
    /// For SRM (flat-peak) files: maps scan_event index → isolation window width (Th).
    pub srm_iso_width_by_event: HashMap<u16, f64>,
    /// Declared source CID energy (eV), keyed by the method XML's one-based
    /// (segment, event) IDs. Applied only with explicit matching trailer IDs.
    pub source_cid_by_method_event: std::collections::BTreeMap<(u16, u16), f64>,
    /// Unit of the collision energies stored in the scan events, when the
    /// embedded instrument method states one for the whole run. The scan
    /// event stores a bare number, so this is the only source of its unit;
    /// `None` when there is no method text, it states no unit, or it states
    /// conflicting units. See [`crate::CollisionEnergySource::ScanEvent`].
    pub scan_event_energy_unit: Option<crate::CollisionEnergyUnit>,
}

// -- Multi-controller metadata --

/// Inferred controller kind. The reader decodes no controller-type code, so
/// it only separates the MS controller from every other controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControllerType {
    /// A controller whose run header has MS scan data.
    Ms,
    /// Any other controller (for example a UV or analog detector channel).
    Other,
}

impl ControllerType {
    fn from_nsegs_ntrailer(ntrailer: u32, nsegs: u32) -> Self {
        // Heuristic: MS controller always has ntrailer > 0 (v64+) or nsegs > 0.
        // Non-MS controllers have ntrailer == 0 and nsegs == 1. No byte that
        // names the kind of a non-MS controller is decoded, so those are Other.
        if ntrailer > 0 || nsegs > 1 {
            Self::Ms
        } else {
            Self::Other
        }
    }
}

/// Minimal metadata about one controller in a multi-controller RAW file.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ControllerInfo {
    /// Zero-based controller index (position in `run_header_addrs`).
    pub index: usize,
    /// File offset to this controller's RunHeader.
    pub run_header_addr: u64,
    /// Whether this controller is the primary MS controller.
    pub is_ms_controller: bool,
    /// Inferred controller type.
    pub controller_type: ControllerType,
    /// First scan number.
    pub first_scan: u32,
    /// Last scan number.
    pub last_scan: u32,
    /// Acquisition start time (minutes).
    pub start_time: f64,
    /// Acquisition end time (minutes).
    pub end_time: f64,
}

// Check the documented enum fields of a v66 preamble, to reject body bytes that
// merely resemble a scan level.
fn is_plausible_v66_preamble(preamble: &[u8; 136]) -> bool {
    crate::Polarity::from_byte(preamble[4]).is_some()
        && crate::ScanMode::from_byte(preamble[5]).is_some()
        && (1..=8).contains(&preamble[6])
        && matches!(
            crate::ScanType::from_byte(preamble[7]),
            Some(scan_type) if scan_type != crate::ScanType::Undefined
        )
        && preamble[10] <= 1
        && crate::Ionization::from_byte(preamble[11]).is_some()
        && crate::Analyzer::from_byte(preamble[40]).is_some()
}

// Validate known variable-length v66 event families against every preamble and
// the exact end of the trailer stream. Stream length alone is ambiguous: a
// 232/288-byte Lumos DIA stream can also fit the older 232/344-byte equation.
fn matches_v66_event_layout<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
    body_primary: usize,
    body_dependent: usize,
) -> Result<bool> {
    let start = r.position();
    let result = (|| {
        if stream_end > r.length()? {
            return Ok(false);
        }
        let mut signature = None;
        let mut preamble = [0u8; 136];
        for _ in 0..n_events {
            let position = r.position();
            if stream_end.saturating_sub(position) < preamble.len() as u64 {
                return Ok(false);
            }
            r.read_bytes_into(&mut preamble)?;
            // Use the stable prefix from this file, plus all documented enum
            // fields, to reject body bytes that merely resemble a scan level.
            let prefix = [preamble[0], preamble[1], preamble[2], preamble[3]];
            let expected = *signature.get_or_insert(prefix);
            if prefix != expected || !is_plausible_v66_preamble(&preamble) {
                return Ok(false);
            }
            let body = if preamble[6] == 1 && preamble[10] == 0 {
                body_primary
            } else {
                body_dependent
            };
            if stream_end.saturating_sub(r.position()) < body as u64 {
                return Ok(false);
            }
            r.seek_to(r.position() + body as u64)?;
        }
        Ok(r.position() == stream_end)
    })();
    r.seek_to(start)?;
    result
}

fn known_v66_body_sizes<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
) -> Result<Option<(usize, usize)>> {
    let stream_bytes = stream_end.saturating_sub(r.position());
    let n = u64::from(n_events);
    const PRIMARY_EVENT: u64 = 232;
    for dependent_event in [344u64, 288] {
        let Some(numerator) = n
            .checked_mul(dependent_event)
            .and_then(|total| total.checked_sub(stream_bytes))
        else {
            continue;
        };
        let gap = dependent_event - PRIMARY_EVENT;
        if numerator % gap != 0 {
            continue;
        }
        let n_primary = numerator / gap;
        // Uniform streams retain their existing size inference below.
        if n_primary == 0 || n_primary >= n {
            continue;
        }
        let body_primary = (PRIMARY_EVENT - 136) as usize;
        let body_dependent = (dependent_event - 136) as usize;
        if matches_v66_event_layout(r, n_events, stream_end, body_primary, body_dependent)? {
            return Ok(Some((body_primary, body_dependent)));
        }
    }
    Ok(None)
}

// Exploris-family events are a 136-byte preamble and a 136-byte body whose
// last u32 is a count of UTF-16LE characters stored right after the body.
// The count is 0 on most events; targeted-MS2 events store the name of their
// inclusion-list entry there, so one stream mixes record sizes and no size
// inferred from the stream length fits. Walk the records by the count and
// return each body size (fixed part plus name) when at least one record
// carries a name, every preamble is plausible, and the last record ends
// exactly at the end of the stream.
fn named_v66_body_sizes<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
) -> Result<Option<Vec<usize>>> {
    walk_v66_bodies(r, n_events, stream_end, 136, false)
}

// Q Exactive and Exploris bodies start with a u32 reaction count followed by
// that many 56-byte reactions (`ScanEvent::read_counted_v66`). The count is 1
// on most events; multiplexed scans store one reaction per precursor, so
// their records are 56 bytes longer for each precursor after the first. Walk
// the records by the reaction count and the name count, for a 136-byte
// (Exploris) or 144-byte (Q Exactive) fixed body, under the same conditions as
// the named walk.
fn counted_v66_body_sizes<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
) -> Result<Option<Vec<usize>>> {
    for fixed_body in [136, 144] {
        if let Some(bodies) = walk_v66_bodies(r, n_events, stream_end, fixed_body, true)? {
            return Ok(Some(bodies));
        }
    }
    Ok(None)
}

// Walk v66 records whose sizes are written in the records. `fixed_body` is the
// body size of an event with one reaction and no name; the name count is the
// last u32 of that fixed part, shifted by any further reactions. Return the
// body sizes when at least one differs from `fixed_body`, every preamble is
// plausible, and the last record ends exactly at `stream_end`.
fn walk_v66_bodies<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
    fixed_body: u64,
    by_reactions: bool,
) -> Result<Option<Vec<usize>>> {
    const PREAMBLE: u64 = 136;
    const REACTION: u64 = 56;
    let start = r.position();
    let result = (|| {
        if stream_end > r.length()? {
            return Ok(None);
        }
        // Grows only with records found inside the stream, so an implausible
        // n_events cannot drive the allocation.
        let mut bodies = Vec::new();
        let mut varied = false;
        let mut preamble = [0u8; PREAMBLE as usize];
        for _ in 0..n_events {
            if stream_end.saturating_sub(r.position()) < PREAMBLE + fixed_body {
                return Ok(None);
            }
            r.read_bytes_into(&mut preamble)?;
            if !is_plausible_v66_preamble(&preamble) {
                return Ok(None);
            }
            let body_start = r.position();
            let mut fixed = fixed_body;
            if by_reactions {
                let Some(extra) = u64::from(r.read_u32()?).checked_sub(1) else {
                    return Ok(None);
                };
                fixed += extra * REACTION;
                if stream_end.saturating_sub(body_start) < fixed {
                    return Ok(None);
                }
            }
            r.seek_to(body_start + fixed - 4)?;
            let name_bytes = 2 * u64::from(r.read_u32()?);
            if stream_end.saturating_sub(r.position()) < name_bytes {
                return Ok(None);
            }
            r.seek_to(r.position() + name_bytes)?;
            varied |= fixed + name_bytes != fixed_body;
            bodies.push((fixed + name_bytes) as usize);
        }
        Ok((varied && r.position() == stream_end).then_some(bodies))
    })();
    r.seek_to(start)?;
    result
}

/// Body sizes of the v66 scan-event records in one stream.
#[derive(Debug, PartialEq)]
enum V66BodySizes {
    /// One body size for primary (MS1) events and one for dependent events.
    ByLevel(usize, usize),
    /// Each record's own body size.
    PerRecord(Vec<usize>),
    /// Each record's own body size, which starts with its reaction count.
    Counted(Vec<usize>),
}

// Choose the body sizes of the v66 scan-event records between the reader's
// position and `stream_end`. Each event = preamble (136 bytes) + body.
//
// Simple instruments (Q Exactive, Exploris): all events are usually identical
// in size, so stream_bytes divides evenly by n_events.
//
// Tribrid instruments (Eclipse, Fusion Lumos): primary (MS1) scans and
// dependent (MS2+) scans have different body layouts:
//   Primary event:   232 bytes total (preamble 136 + body 96)
//   Dependent event: 288 or 344 bytes total (body 152 or 208)
// Lumos DIA (PXD031322) uses 232/288; Eclipse EThcD and other Lumos
// workflows use 232/344.
//
// Exploris events that carry a name (targeted MS2 with a named inclusion
// list) are 272 bytes plus the name, so each record has its own size.
// Multiplexed scans on Q Exactive and Exploris instruments are 56 bytes longer
// per precursor after the first.
//
// Walk the tribrid, the named and the counted layouts first; each is used only
// if it ends exactly at the end of the stream. A stream of such records can
// divide evenly by n_events, so the walks precede the uniform case. Otherwise
// infer the sizes from the stream length.
fn v66_body_sizes<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
    preamble_size: usize,
) -> Result<V66BodySizes> {
    if n_events == 0 {
        return Ok(V66BodySizes::ByLevel(0, 0));
    }
    if let Some((primary, dependent)) = known_v66_body_sizes(r, n_events, stream_end)? {
        return Ok(V66BodySizes::ByLevel(primary, dependent));
    }
    if let Some(bodies) = named_v66_body_sizes(r, n_events, stream_end)? {
        return Ok(V66BodySizes::PerRecord(bodies));
    }
    if let Some(bodies) = counted_v66_body_sizes(r, n_events, stream_end)? {
        return Ok(V66BodySizes::Counted(bodies));
    }
    let stream_bytes = stream_end.saturating_sub(r.position());
    let n = u64::from(n_events);
    if stream_bytes.is_multiple_of(n) {
        // Uniform event size (Q Exactive, Exploris, etc.)
        let body = ((stream_bytes / n) as usize).saturating_sub(preamble_size);
        return Ok(V66BodySizes::ByLevel(body, body));
    }
    // Variable-length events: tribrid Orbitrap instruments.
    // Known sizes: primary=232, dependent=344 (body 96 and 208).
    const PRIMARY_EVENT: u64 = 232;
    const DEPENDENT_EVENT: u64 = 344;
    let gap = DEPENDENT_EVENT - PRIMARY_EVENT;
    // n_primary * PRIMARY_EVENT + n_dependent * DEPENDENT_EVENT = stream_bytes
    // n_primary + n_dependent = n
    // => n_primary = (n * DEPENDENT_EVENT - stream_bytes) / gap
    let n_primary_numerator = n
        .saturating_mul(DEPENDENT_EVENT)
        .saturating_sub(stream_bytes);
    if n_primary_numerator % gap == 0 {
        let n_primary = n_primary_numerator / gap;
        let n_dependent = n.saturating_sub(n_primary);
        let total_check = n_primary * PRIMARY_EVENT + n_dependent * DEPENDENT_EVENT;
        if total_check == stream_bytes {
            // Verified: use the tribrid sizes.
            return Ok(V66BodySizes::ByLevel(
                (PRIMARY_EVENT as usize).saturating_sub(preamble_size),
                (DEPENDENT_EVENT as usize).saturating_sub(preamble_size),
            ));
        }
    }
    // Fallback: use floor-average uniform body
    let body = ((stream_bytes / n) as usize).saturating_sub(preamble_size);
    Ok(V66BodySizes::ByLevel(body, body))
}

impl RawFileReader {
    /// Open and parse a RAW file from a reader.
    pub fn open<R: Read + Seek>(source: R) -> Result<Self> {
        let mut r = BinaryReader::new(source);

        // 1. FileHeader
        let header = FileHeader::read(&mut r)?;
        let version = header.version;

        // 2. SeqRow
        let seq_row = SeqRow::read(&mut r, version)?;

        // 3. ASInfo (read and discard preamble + string)
        let _as_preamble = r.read_bytes(24)?; // ASInfoPreamble: 24 bytes
        let _as_text = r.read_pascal_string()?;

        // 4. RawFileInfo
        let raw_file_info = RawFileInfo::read(&mut r, version)?;

        // 5. Extract addresses
        let data_addr = raw_file_info.preamble.data_addr;

        // 6. Select the MS controller RunHeader.
        // Multi-controller files (e.g. UV + MS) have one RunHeader per controller.
        // The MS controller has ntrailer > 0 (v64+) or first_scan <= last_scan with
        // nsegs > 0 (v63 and earlier). We iterate all addresses and pick the best.
        let (run_header, run_header_end) = {
            let addrs = &raw_file_info.preamble.run_header_addrs;
            let mut chosen = None;
            for &addr in addrs {
                if addr == 0 {
                    continue;
                }
                r.seek_to(addr)?;
                let rh = RunHeader::read(&mut r, version)?;
                // Heuristic for identifying the MS controller:
                // 1. For v64+: ntrailer > 0 (scan events present) - catches most instruments.
                // 2. For all versions: RunHeader.data_addr == preamble.data_addr - the MS
                //    controller's scan data begins at the same address the preamble declares.
                //    This catches TSQ/triple-quad instruments where ntrailer=0 (no scan events).
                // 3. Pre-v64 fallback: valid scan range with nsegs > 0.
                let is_ms = if version >= 64 {
                    rh.ntrailer > 0 || rh.data_addr == data_addr
                } else {
                    rh.sample_info.last_scan_number >= rh.sample_info.first_scan_number
                        && rh.nsegs > 0
                };
                if is_ms {
                    chosen = Some((rh, r.position()));
                    break;
                }
            }
            // Fall back to first address if no MS controller found
            match chosen {
                Some(found) => found,
                None => {
                    r.seek_to(addrs[0])?;
                    let rh = RunHeader::read(&mut r, version)?;
                    (rh, r.position())
                }
            }
        };

        let first_scan = run_header.sample_info.first_scan_number;
        let last_scan = run_header.sample_info.last_scan_number;
        let num_scans = compute_num_scans(first_scan, last_scan);

        // 7. Scan index
        r.seek_to(run_header.scan_index_addr)?;
        r.check_count(
            num_scans as u64,
            ScanIndexEntry::min_size_for_version(version),
        )?;
        let mut scan_index = Vec::with_capacity(num_scans as usize);
        for _ in 0..num_scans {
            scan_index.push(ScanIndexEntry::read(&mut r, version)?);
        }

        // 8. Scan event trailer
        r.seek_to(run_header.scan_trailer_addr)?;
        let n_events = if version >= 64 {
            // v64+: first u32 is a preamble (not count); use ntrailer from RunHeader
            let _preamble = r.read_u32()?;
            run_header.ntrailer
        } else {
            r.read_u32()?
        };
        // For v66, compute per-event body sizes from the stream's address range.
        // The scan event stream spans [scan_trailer_addr+4 .. scan_params_addr).
        let preamble_size = ScanEventPreamble::size_for_version(version);
        let v66_bodies = if version >= 66 {
            v66_body_sizes(&mut r, n_events, run_header.scan_params_addr, preamble_size)?
        } else {
            V66BodySizes::ByLevel(0, 0)
        };
        // Each event consumes at least its preamble on disk (the body may add
        // more, but the preamble alone is a safe lower bound for the count check).
        r.check_count(n_events as u64, preamble_size as u64)?;
        let mut scan_events = Vec::with_capacity(n_events as usize);
        for i in 0..n_events as usize {
            scan_events.push(match &v66_bodies {
                V66BodySizes::ByLevel(primary, dependent) => {
                    ScanEvent::read(&mut r, version, *primary, *dependent)?
                }
                V66BodySizes::PerRecord(bodies) => {
                    ScanEvent::read(&mut r, version, bodies[i], bodies[i])?
                }
                V66BodySizes::Counted(bodies) => ScanEvent::read_counted_v66(&mut r, bodies[i])?,
            });
        }

        // 9. Error log
        let n_errors = run_header.sample_info.error_log_length;
        let error_log = if n_errors > 0 {
            r.seek_to(run_header.error_log_addr)?;
            if version >= 64 {
                let _preamble = r.read_u32()?;
            }
            // Minimum on-disk size of one entry: f32 time (4) + u32 pascal
            // string char count (4), i.e. an empty message.
            r.check_count(n_errors as u64, 8)?;
            let mut log = Vec::with_capacity(n_errors as usize);
            for _ in 0..n_errors {
                log.push(ErrorEntry::read(&mut r)?);
            }
            log
        } else {
            // Ensure reader is positioned at error_log_addr even when empty.
            r.seek_to(run_header.error_log_addr)?;
            Vec::new()
        };
        // The GDH for scan parameters immediately follows the error-log entries.
        // Do NOT seek back to error_log_addr - doing so would cause find_forward
        // to scan over the scan_index (which may sit between error_log and
        // scan_trailer in some file layouts), creating a CPU-spinning O(n) search
        // through megabytes of binary scan data.
        let after_error_log = r.position();

        // 10. Scan parameters (trailer extra) - GenericData format in v64+.
        //     The schema (GDH) is written just after the error-log entries;
        //     the records are written at `scan_params_addr` (tail of file)
        //     with NO stream preamble - records begin directly at
        //     scan_params_addr. Any bytes after the last record are trailing
        //     padding and can be ignored.
        let (scan_parameters_header, scan_parameters, verified_gc_params) = if version >= 64 {
            // Search from after the error log entries up to scan_trailer.
            // This skips any scan_index data that may sit in between.
            let scan_distance = run_header.scan_trailer_addr.saturating_sub(after_error_log);
            // Estimate per-record size from the tail of the file using integer
            // division. Any remainder bytes are trailing data, not a preamble.
            let file_size = r.length()?;
            let tail = file_size.saturating_sub(run_header.scan_params_addr);
            let expected_record_size = if num_scans > 0 && tail > 0 {
                let per_scan = tail / num_scans as u64;
                if per_scan >= 4 {
                    Some(per_scan as usize)
                } else {
                    None
                }
            } else {
                None
            };
            // The GC files in Zenodo 6559101 have a single BoolYesNo
            // field. The multi-field search would select a later, unrelated
            // schema whose records cannot fit. Keep the usual count checks.
            let single = if version == 66
                && run_header.ntrailer == 0
                && num_scans > 0
                && run_header.nparams == num_scans
                && tail == u64::from(num_scans) + 4
                && run_header.scan_index_addr <= run_header.scan_params_addr
            {
                let distance = run_header.scan_index_addr.saturating_sub(after_error_log);
                let candidate = crate::gc_v66::saturation_header(
                    &r.read_bytes(distance.min(4 * 1024 * 1024) as usize)?,
                );
                r.seek_to(after_error_log)?;
                candidate
            } else {
                None
            };
            // Only this path verifies the GC descriptor, count and Boolean
            // bytes. Finding a generic schema cannot qualify a GC file.
            let verified = single.is_some();
            if verified {
                r.seek_to(run_header.scan_params_addr)?;
                if r.read_bytes(num_scans as usize)?.iter().any(|&v| v > 1) {
                    return Err(Error::UnrecognizedScanRecord {
                        offset: run_header.scan_params_addr,
                    });
                }
            }
            let header = match single {
                Some(header) => Some(header),
                None => {
                    GenericDataHeader::find_forward(&mut r, scan_distance, expected_record_size)?
                }
            };
            match header {
                Some(hdr) => {
                    // Records start directly at scan_params_addr - no stream preamble.
                    r.seek_to(run_header.scan_params_addr)?;
                    r.check_count(num_scans as u64, hdr.fixed_record_size().max(1) as u64)?;
                    let mut params = Vec::with_capacity(num_scans as usize);
                    for _ in 0..num_scans {
                        params.push(GenericRecord::read(&mut r, &hdr)?);
                    }
                    (hdr, params, verified)
                }
                None => (GenericDataHeader { fields: Vec::new() }, Vec::new(), false),
            }
        } else {
            (GenericDataHeader { fields: Vec::new() }, Vec::new(), false)
        };

        // 11. Instrument status log. A failure does not fail the open, but
        //     it is recorded in `status_log_error`, never left as an empty
        //     log that looks valid.
        let (inst_log_header, inst_log, status_log_error) = if version >= 57 {
            match read_status_log(
                &mut r,
                run_header_end,
                run_header.inst_log_addr,
                run_header.sample_info.inst_log_length,
                run_header.error_log_addr,
            ) {
                Ok((hdr, log)) => (hdr, log, None),
                Err(e) => (
                    GenericDataHeader { fields: Vec::new() },
                    Vec::new(),
                    Some(e),
                ),
            }
        } else {
            (
                GenericDataHeader { fields: Vec::new() },
                Vec::new(),
                Some(format!(
                    "status-log decoding is not supported for file version {version}"
                )),
            )
        };

        let inst_log_time_axis = status_log_time_axis(&inst_log);

        // Detect flat-peak (TSQ/SRM) format.
        // Reliable indicator: ntrailer == 0 means no scan event trailer was written, which
        // is the case for all TSQ/triple-quad SRM instruments.
        // Fallback: first scan data_size < 100 (catches edge cases with tiny SRM windows).
        // In the flat format, data_size is the number of MRM peaks, not bytes.
        let flat_peaks = run_header.ntrailer == 0
            || scan_index
                .first()
                .map(|e| e.data_size < 100)
                .unwrap_or(false);

        // Classify scan format and device family.
        let first_analyzer = scan_events.first().and_then(|e| e.preamble.analyzer());

        // For SRM (flat-peak) files, read the entire pre-scan-data region so that
        // we can extract Q1 values from the method/transition table stored there.
        // For other instruments, read only 64 KB for instrument model detection.
        let scan_window_cap = if flat_peaks { data_addr } else { 64 * 1024u64 };
        let window_len = scan_window_cap.min(data_addr);
        let metadata_window = if window_len > 0 {
            r.seek_to(0)?;
            r.read_bytes(window_len as usize).unwrap_or_default()
        } else {
            Vec::new()
        };
        // Only needed when the metadata window names no model (#59); a failed
        // read leaves the model undetected.
        // Layout confirmed on v57, v64, and v66 files.
        let inst_id_models = if version >= 57 {
            read_inst_id_models(&mut r, run_header_end).unwrap_or_default()
        } else {
            Vec::new()
        };
        // All BinaryReader operations are complete; reclaim the underlying source so
        // it can be used for on-demand reads (e.g. Q3 window table from scan records).
        let mut source = r.into_inner();
        let detected = crate::device::DeviceFamily::detect_instrument(
            &metadata_window,
            &header.audit_start.tag2,
            &seq_row.inst_method,
            first_analyzer,
        );
        let detected = match detected.model {
            Some(_) => detected,
            None => crate::device::DeviceFamily::detect_from_model_strings(&inst_id_models)
                .unwrap_or(detected),
        };
        let device_family = detected.family;
        let instrument_model = detected.model;
        let tsq_gc = instrument_model == Some("TSQ 8000 Evo");
        // Files with scan events keep the packet-header path. Only files that
        // would otherwise be read as flat SRM peaks need the GC checks.
        let scan_format = if version == 66 && flat_peaks && (tsq_gc || verified_gc_params) {
            if !tsq_gc
                || !verified_gc_params
                || run_header.nsegs != 1
                || !raw_file_info.preamble.method_file_present
                || metadata_window.len() > 4 * 1024 * 1024
            {
                return Err(Error::UnsupportedOperation("unverified GC acquisition"));
            }
            crate::gc_v66::verify_full_scan(
                &metadata_window,
                &scan_index,
                data_addr,
                run_header.own_addr,
            )?;
            crate::ScanDataFormat::GcV66
        } else {
            crate::ScanDataFormat::detect(version, flat_peaks)
        };
        let flat_peaks = scan_format.is_flat();

        // For SRM files: extract Q1 masses, Q3 window pairs, and collision energies
        // from the pre-scan-data header region and/or the scan data records.
        //
        // v66 (TSQ Quantiva / TSQ Altis, FlatV66):
        //   Transition channel records sit in the pre-scan metadata window.
        //   Each entry appears to have an 8-byte aligned stride where fields are primarily 64-bit IEEE 754 floats:
        //     [+0]:   scan_event (u32) + padding / flags (u32)
        //     [+8]:   Q1 precursor m/z (f64)
        //     [+16]:  Q3_lo product ion window lower bound (f64)
        //     [+24]:  Q3_hi product ion window upper bound (f64)
        //     [+32]:  collision energy in Volts (f64)
        //     [+40]:  repeat collision energy in Volts (f64, exact duplicate of [+32])
        //     [+48]:  likely base dwell time in ms (f64, observed 10.0 or 0.0)
        //     [+56]:  repeat base dwell time in ms (f64)
        //     [+64]:  zero / reserved (f64)
        //     [+72]:  RF lens / tube lens voltage in Volts (f64)
        //     [+80]:  unknown parameter (f64, typically 100000.0 or 0.0)
        //     [+88]:  zero / reserved (f64)
        //     [+96]:  scheduled retention time start in minutes (f64)
        //     [+104]: scheduled retention time end in minutes (f64)
        //     [+112]: method configured dwell time in ms (f64)
        //     [+120]: Q1 isolation window width / FWHM (f64)
        //     [+128]: Q3 isolation window width / FWHM (f64)
        //
        //   Anchor: scan_index.high_mz equals the Q3_hi of the highest-Q3 channel for each
        //   event class. Q3 window pairs come from the per-scan record header.
        //   Collision energy: extracted from CE at [+32] of the anchored transition channel.
        //   Disambiguation: matched on both Q3_hi and scan_event at [+0] to disambiguate shared product ions.
        //   Note: `srm_ce_by_event` stores a single scalar f64 per scan event representing the
        //   highest-Q3 channel (surfaced in standard `collision_energy`). When a multi-channel
        //   scan event defines disparate collision energies across its individual product ion
        //   transitions, all individual channel CEs are recorded in `srm_ces_by_event` and
        //   exposed via the `opentfraw.srm_collision_energies` extra field.

        //
        // v63 (TSQ Quantum / TSQ Vantage, FlatV63):
        //   Transition table layout: 72-byte records; Q1 at [+16], Q3_center at [+24],
        //   Q3_width at [+32], CE at [+48].  scan_index.low_mz/high_mz hold the instrument
        //   scan range (not per-transition values), so the high_mz anchor does not apply.
        //   Q3 centers come from the first scan's peak list; Q3 windows are computed as
        //   Q3_center ± Q3_width/2.
        let mut v63_transition_events_skipped = 0usize;
        let (
            srm_q1_by_event,
            srm_q3_windows,
            srm_ce_by_event,
            srm_ces_by_event,
            srm_dwell_by_event,
            srm_rf_lens_by_event,
            srm_iso_width_by_event,
        ) = {
            use crate::scan_format::ScanDataFormat;
            match (flat_peaks, scan_format) {
                (true, ScanDataFormat::FlatV66) if metadata_window.len() >= 24 => {
                    // --- v66 Q1 extraction: anchor on scan_index.high_mz ---
                    let mut event_q3_hi: HashMap<u16, f64> = HashMap::new();
                    for entry in &scan_index {
                        if entry.high_mz > 5.0 && entry.high_mz < 2000.0 {
                            event_q3_hi.entry(entry.scan_event).or_insert(entry.high_mz);
                        }
                    }
                    let data = &metadata_window;
                    let mut q1_map: HashMap<u16, f64> = HashMap::new();
                    let mut ce_map: HashMap<u16, f64> = HashMap::new();
                    let mut ces_map: HashMap<u16, Vec<f64>> = HashMap::new();
                    let mut dwell_map: HashMap<u16, f64> = HashMap::new();
                    let mut rf_lens_map: HashMap<u16, f64> = HashMap::new();
                    let mut iso_width_map: HashMap<u16, f64> = HashMap::new();

                    'outer_v66: for (&event, &q3_hi_target) in &event_q3_hi {
                        let end = data.len().saturating_sub(8);
                        if let Some((i, q1)) = flatv66_event_transition(data, event, q3_hi_target)?
                        {
                            q1_map.insert(event, q1);
                            if let Ok(ce) = crate::bytes::read_f64_le(data, i + 8) {
                                if (0.0..500.0).contains(&ce) {
                                    ce_map.insert(event, ce);
                                }
                            }
                            if let Ok(rf) = crate::bytes::read_f64_le(data, i + 48) {
                                if (0.0..500.0).contains(&rf) {
                                    rf_lens_map.insert(event, rf);
                                }
                            }
                            if let Ok(dwell) = crate::bytes::read_f64_le(data, i + 88) {
                                if (0.0..5000.0).contains(&dwell) && dwell > 0.0 {
                                    dwell_map.insert(event, dwell);
                                }
                            }
                            if let Ok(iso_w) = crate::bytes::read_f64_le(data, i + 96) {
                                if (0.0..50.0).contains(&iso_w) && iso_w > 0.0 {
                                    iso_width_map.insert(event, iso_w);
                                }
                            }
                            continue 'outer_v66;
                        }
                        // Fallback: match on Q3_hi alone if scan_event was unindexed
                        for i in 16..end {
                            let hi = crate::bytes::read_f64_le(data, i)?;
                            if (hi - q3_hi_target).abs() < 0.002 {
                                let lo = crate::bytes::read_f64_le(data, i - 8)?;
                                if hi > lo && (hi - lo) < 0.1 {
                                    let q1 = crate::bytes::read_f64_le(data, i - 16)?;
                                    if q1 > 10.0 && q1 < 3000.0 {
                                        q1_map.insert(event, q1);
                                        if let Ok(ce) = crate::bytes::read_f64_le(data, i + 8) {
                                            if (0.0..500.0).contains(&ce) {
                                                ce_map.insert(event, ce);
                                            }
                                        }
                                        if let Ok(rf) = crate::bytes::read_f64_le(data, i + 48) {
                                            if (0.0..500.0).contains(&rf) {
                                                rf_lens_map.insert(event, rf);
                                            }
                                        }
                                        if let Ok(dwell) = crate::bytes::read_f64_le(data, i + 88) {
                                            if (0.0..5000.0).contains(&dwell) && dwell > 0.0 {
                                                dwell_map.insert(event, dwell);
                                            }
                                        }
                                        if let Ok(iso_w) = crate::bytes::read_f64_le(data, i + 96) {
                                            if (0.0..50.0).contains(&iso_w) && iso_w > 0.0 {
                                                iso_width_map.insert(event, iso_w);
                                            }
                                        }
                                        continue 'outer_v66;
                                    }
                                }
                            }
                        }
                    }

                    // Collect all channel CEs per precursor. The on-disk event ID
                    // is a u32, so it is matched at full width against the
                    // indexed (u16) events.
                    if data.len() >= 48 {
                        let all_channels = flatv66_event_channels(data, &event_q3_hi)?;

                        // Determine if any scan event contains multiple channels (e.g. multi-transition SRM)
                        let mut event_counts: HashMap<u16, usize> = HashMap::new();
                        for &(ev, _, _) in &all_channels {
                            *event_counts.entry(ev).or_default() += 1;
                        }
                        let multi_channel_events = event_counts.values().any(|&c| c > 1);

                        if multi_channel_events {
                            // Multiple transition channels grouped under each scan event
                            for (ev, _, ce) in all_channels {
                                ces_map.entry(ev).or_default().push(ce);
                            }
                        } else {
                            // Single transition channel per scan event: group transitions sharing the same precursor m/z
                            for &(ev, q1, _) in &all_channels {
                                let same_precursor_ces: Vec<f64> = all_channels
                                    .iter()
                                    .filter(|&&(_, q, _)| (q - q1).abs() < 0.05)
                                    .map(|&(_, _, ce)| ce)
                                    .collect();
                                ces_map.insert(ev, same_precursor_ces);
                            }
                        }
                    }
                    // --- v66 Q3 window extraction: read per-scan record header ---
                    let mut seen: HashMap<u16, bool> = HashMap::new();
                    let mut q3_map: HashMap<u16, Vec<(f32, f32)>> = HashMap::new();
                    for entry in &scan_index {
                        if seen.contains_key(&entry.scan_event) {
                            continue;
                        }
                        seen.insert(entry.scan_event, true);
                        let windows = crate::scan_data::read_scan_srm_v66_windows(
                            &mut source,
                            data_addr,
                            entry.offset,
                        )?;
                        if !windows.is_empty() {
                            q3_map.insert(entry.scan_event, windows);
                        }
                    }
                    (
                        q1_map,
                        q3_map,
                        ce_map,
                        ces_map,
                        dwell_map,
                        rf_lens_map,
                        iso_width_map,
                    )
                }
                (true, ScanDataFormat::FlatV63) => {
                    // --- v63 Q1 + Q3 window + CE extraction ---
                    // Read peaks from the first scan of each event class; each peak's mz
                    // is the Q3 center for that channel.  Search the pre-data region for
                    // the Q3_center value to find Q1, Q3_width, and CE from the transition
                    // table.  Q3 windows are computed as (Q3_center - width/2, Q3_center + width/2).
                    let mut seen: HashMap<u16, bool> = HashMap::new();
                    let mut q1_map: HashMap<u16, f64> = HashMap::new();
                    let mut q3_map: HashMap<u16, Vec<(f32, f32)>> = HashMap::new();
                    let mut ce_map: HashMap<u16, f64> = HashMap::new();
                    let data = &metadata_window;
                    for entry in &scan_index {
                        let ev = entry.scan_event;
                        if seen.contains_key(&ev) {
                            continue;
                        }
                        seen.insert(ev, true);
                        let peaks = match read_flat_peaks_checked(
                            &mut source,
                            data_addr,
                            entry.offset,
                            entry.data_size,
                            &FlatScanIndex::of(entry),
                        ) {
                            Ok(p) if !p.peaks.is_empty() => p.peaks,
                            _ => {
                                // The event's first scan has no readable peaks
                                // to anchor a transition on.
                                v63_transition_events_skipped += 1;
                                continue;
                            }
                        };
                        // Use the first peak's mz as Q3_center anchor.
                        if let Some((q1, q3w, ce)) = search_v63_transition(data, peaks[0].mz) {
                            q1_map.insert(ev, q1);
                            ce_map.insert(ev, ce);
                            let half = (q3w / 2.0) as f32;
                            let windows: Vec<(f32, f32)> = peaks
                                .iter()
                                .map(|p| (p.mz as f32 - half, p.mz as f32 + half))
                                .collect();
                            q3_map.insert(ev, windows);
                        } else {
                            v63_transition_events_skipped += 1;
                        }
                    }
                    (
                        q1_map,
                        q3_map,
                        ce_map,
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                    )
                }
                _ => (
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                ),
            }
        };

        let mut reader = Self {
            header,
            seq_row,
            raw_file_info,
            run_header,
            scan_index,
            scan_events,
            scan_parameters_header,
            scan_parameters,
            error_log,
            inst_log_header,
            inst_log,
            inst_log_time_axis,
            status_log_error,
            version,
            num_scans,
            data_addr,
            flat_peaks,
            scan_format,
            v63_transition_events_skipped,
            peak_counts_recovered: std::sync::atomic::AtomicUsize::new(0),
            peak_counts_unverified: std::sync::atomic::AtomicUsize::new(0),
            device_family,
            instrument_model,
            srm_q1_by_event,
            srm_q3_windows,
            srm_ce_by_event,
            srm_ces_by_event,
            srm_dwell_by_event,
            srm_rf_lens_by_event,
            srm_iso_width_by_event,
            source_cid_by_method_event: Default::default(),
            scan_event_energy_unit: None,
        };
        let window = reader.method_window(&mut source)?;
        if let Some(text) = window.as_deref().and_then(method_settings_text) {
            reader.source_cid_by_method_event =
                crate::instrument_method::source_cid_settings(&text);
            reader.scan_event_energy_unit = crate::instrument_method::scan_event_energy_unit(&text);
        }
        // The text that states the collision-energy unit is not always the
        // one `method_settings_text` picks (on Fusion Lumos and LTQ Orbitrap
        // files the longest text block is a device description). Every text
        // block of the region is searched instead; a conflicting statement
        // anywhere still leaves the unit unknown.
        if reader.scan_event_energy_unit.is_none() {
            if let Some(window) = window.as_deref() {
                let text = utf16le_text_blocks(window, 64).join("\n");
                reader.scan_event_energy_unit =
                    crate::instrument_method::scan_event_energy_unit(&text);
            }
        }
        Ok(reader)
    }

    /// Open a RAW file from a path.
    pub fn open_path(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let reader = std::io::BufReader::new(file);
        Self::open(reader)
    }

    /// Enumerate all controllers in this RAW file.
    ///
    /// Multi-detector acquisition systems write one [`RunHeader`] per
    /// controller (MS, UV, PDA, Analog). This method parses all controller
    /// headers and returns a `Vec<ControllerInfo>` with basic metadata for
    /// each. The primary MS controller can be identified via
    /// [`ControllerInfo::is_ms_controller`].
    ///
    /// For single-controller files (the common case), this returns a
    /// one-element vec with the MS controller.
    pub fn controllers<R: Read + Seek>(&self, source: &mut R) -> Result<Vec<ControllerInfo>> {
        let mut r = BinaryReader::new(source);
        let addrs = &self.raw_file_info.preamble.run_header_addrs;
        let mut infos = Vec::with_capacity(addrs.len());
        for (i, &addr) in addrs.iter().enumerate() {
            if addr == 0 {
                continue;
            }
            r.seek_to(addr)?;
            let rh = RunHeader::read(&mut r, self.version)?;
            let is_ms = if self.version >= 64 {
                rh.ntrailer > 0 || rh.data_addr == self.data_addr
            } else {
                rh.nsegs > 0
            };
            let ct = if is_ms {
                ControllerType::Ms
            } else {
                ControllerType::from_nsegs_ntrailer(rh.ntrailer, rh.nsegs)
            };
            infos.push(ControllerInfo {
                index: i,
                run_header_addr: addr,
                is_ms_controller: is_ms,
                controller_type: ct,
                first_scan: rh.sample_info.first_scan_number,
                last_scan: rh.sample_info.last_scan_number,
                start_time: rh.sample_info.start_time,
                end_time: rh.sample_info.end_time,
            });
        }
        Ok(infos)
    }

    /// Look up the [`ScanIndexEntry`] for a 1-based scan number, bounds- and
    /// underflow-checked.
    ///
    /// `scan_number` is caller-provided (and, via the public API, ultimately
    /// file/user controlled) and `first_scan_number` is itself an untrusted
    /// value read from the file, so a plain `scan_number - first_scan_number`
    /// subtraction can underflow when `scan_number` is smaller - not just an
    /// "index too large" situation. Both cases are simply out of range.
    fn scan_index_entry(&self, scan_number: u32) -> Result<&ScanIndexEntry> {
        let idx = scan_number_to_index(scan_number, self.run_header.sample_info.first_scan_number)
            .ok_or(Error::AddressOutOfRange(scan_number as u64))?;
        self.scan_index
            .get(idx)
            .ok_or(Error::AddressOutOfRange(scan_number as u64))
    }

    /// Read a single scan data packet (PacketHeader format).
    pub fn read_scan<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<ScanDataPacket> {
        let entry = self.scan_index_entry(scan_number)?;
        if self.scan_format == crate::ScanDataFormat::GcV66 {
            return Err(Error::UnsupportedOperation(
                "GC full scans have no packet header",
            ));
        }
        // Both are untrusted u64 values read from the file (a
        // RawFileInfo address and a ScanIndexEntry offset); saturate
        // instead of panicking on overflow for a corrupt combination.
        let abs_offset = self.data_addr.saturating_add(entry.offset);
        source.seek(SeekFrom::Start(abs_offset))?;
        let mut r = BinaryReader::new(source);
        ScanDataPacket::read(&mut r)
    }

    /// Read a single scan packet's centroid peaks and FT label data
    /// (resolution and the stored noise / baseline nodes), skipping the profile signal for speed.
    ///
    /// Only valid for PacketHeader-format files; TSQ/SRM scans carry no FT
    /// label data.
    pub fn read_scan_labels<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<ScanDataPacket> {
        use crate::scan_format::ScanDataFormat;
        if self.scan_format != ScanDataFormat::PacketHeader {
            return Err(Error::UnsupportedOperation(
                "centroid_labels / read_scan_labels requires a PacketHeader file (Orbitrap/ion-trap); TSQ/SRM files carry no FT label data",
            ));
        }
        let entry = self.scan_index_entry(scan_number)?;
        // Both are untrusted u64 values read from the file (a
        // RawFileInfo address and a ScanIndexEntry offset); saturate
        // instead of panicking on overflow for a corrupt combination.
        let abs_offset = self.data_addr.saturating_add(entry.offset);
        source.seek(SeekFrom::Start(abs_offset))?;
        let mut r = BinaryReader::new(source);
        ScanDataPacket::read_skip_profile(&mut r)
    }

    /// Read a single scan as flat peaks (TSQ/SRM format).
    ///
    /// In this format, `entry.offset` is the cumulative end byte offset within
    /// the data stream. Peaks are (f32, f32) pairs at the end of each record.
    ///
    /// The record does not state its peak count. When the default count
    /// disagrees with the scan index (intensity sum, m/z range, ascending
    /// m/z), the one count that agrees is used (a recovered scan), and when
    /// no single count agrees the default peaks are returned unverified. This method drops
    /// that information: call [`Self::read_scan_flat_checked`] to see it, or
    /// read [`Self::peak_counts_recovered`] and
    /// [`Self::peak_counts_unverified`] afterwards. Every call through here
    /// is counted.
    pub fn read_scan_flat<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        Ok(self.read_scan_flat_checked(source, scan_number)?.0)
    }

    /// [`Self::read_scan_flat`], also reporting how the peak count was
    /// settled, see [`PeakCountCheck`]. TSQ Vantage files (format version 63)
    /// have scans that are not `Agreed` (1,969 of 35,098 in PXD020246, all
    /// `Recovered`).
    ///
    /// Each call that returns `Recovered` or `Unverified` adds one to
    /// [`Self::peak_counts_recovered`] or [`Self::peak_counts_unverified`].
    pub fn read_scan_flat_checked<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<(Vec<Peak>, PeakCountCheck)> {
        let entry = self.scan_index_entry(scan_number)?;
        if self.scan_format == crate::ScanDataFormat::GcV66 {
            return Err(Error::UnsupportedOperation(
                "GC full scans are not flat SRM",
            ));
        }
        let flat = read_flat_peaks_checked(
            source,
            self.data_addr,
            entry.offset,
            entry.data_size,
            &FlatScanIndex::of(entry),
        )?;
        match flat.check {
            PeakCountCheck::Recovered => {
                self.peak_counts_recovered
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PeakCountCheck::Unverified => {
                self.peak_counts_unverified
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PeakCountCheck::Agreed => {}
        }
        Ok((flat.peaks, flat.check))
    }

    /// Flat-peak decodes since this reader was opened whose peak count was
    /// recovered from the scan index (see [`PeakCountCheck::Recovered`]).
    /// Counts decodes, not distinct scans: reading a scan twice counts it
    /// twice. The decodes at open time (the SRM transition search) are not
    /// counted.
    pub fn peak_counts_recovered(&self) -> usize {
        self.peak_counts_recovered
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Flat-peak decodes since this reader was opened whose peak count is
    /// unverified (see [`PeakCountCheck::Unverified`]); counted like
    /// [`Self::peak_counts_recovered`].
    pub fn peak_counts_unverified(&self) -> usize {
        self.peak_counts_unverified
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Read a single scan in v66 SRM format (TSQ Quantiva / TSQ Altis).
    ///
    /// `entry.offset` is the START byte offset within the data stream.
    /// The record is fixed-size (`entry.data_size` bytes) and contains:
    ///   n_peaks (u32), header, m/z window table, then peak triplets.
    pub fn read_scan_srm_v66<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        let entry = self.scan_index_entry(scan_number)?;
        if self.scan_format == crate::ScanDataFormat::GcV66 {
            return Err(Error::UnsupportedOperation("GC full scans are not SRM"));
        }
        read_scan_srm_v66(source, self.data_addr, entry.offset, entry.data_size)
    }

    fn read_gc_peaks<R: Read + Seek>(&self, source: &mut R, scan_number: u32) -> Result<Vec<Peak>> {
        let entry = self.scan_index_entry(scan_number)?;
        let idx = (scan_number - self.run_header.sample_info.first_scan_number) as usize;
        let previous = idx.checked_sub(1).map(|i| self.scan_index[i].offset);
        let peaks = crate::gc_v66::read_peaks(source, self.data_addr, previous, entry.offset)?;
        if peaks.is_empty() && entry.total_current > 0.0 {
            return Err(Error::UnrecognizedScanRecord {
                offset: entry.offset,
            });
        }
        Ok(peaks)
    }

    /// Read a single scan's peaks using whichever decoder matches this file's
    /// scan-data format.
    ///
    /// This is the recommended high-level entry point. It dispatches on
    /// [`Self::scan_format`] so callers do not have to know whether a file is
    /// a TSQ SRM run (flat peaks) or an Orbitrap/ion-trap acquisition
    /// (PacketHeader records).
    ///
    /// The returned `Vec<Peak>` contains centroided peaks regardless of the
    /// underlying format. For PacketHeader files that also contain a profile
    /// signal, use [`Self::read_scan`] to access both.
    ///
    /// For TSQ Vantage (v63) files this is [`Self::read_scan_flat`]: a scan
    /// whose peak count was recovered or is unverified is counted, not marked.
    pub fn read_scan_peaks<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        use crate::scan_format::ScanDataFormat;
        match self.scan_format {
            ScanDataFormat::PacketHeader => {
                let pkt = self.read_scan(source, scan_number)?;
                Ok(pkt.peaks)
            }
            ScanDataFormat::FlatV63 => self.read_scan_flat(source, scan_number),
            ScanDataFormat::FlatV66 => self.read_scan_srm_v66(source, scan_number),
            ScanDataFormat::GcV66 => self.read_gc_peaks(source, scan_number),
        }
    }

    /// Read centroided peaks only, skipping profile data.
    ///
    /// For PacketHeader files (Orbitrap / ion-trap), this skips the large
    /// profile-data section, making it 2-10× faster than
    /// [`Self::read_scan_peaks`] when only centroided m/z and intensity values
    /// are needed (e.g. mzML export, peak area queries).
    ///
    /// For TSQ/SRM files this is identical to [`Self::read_scan_peaks`]; use
    /// [`Self::read_peaks_only_checked`] to learn whether a v63 scan's peak
    /// count was recovered or is unverified.
    pub fn read_peaks_only<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        use crate::scan_format::ScanDataFormat;
        match self.scan_format {
            ScanDataFormat::PacketHeader => {
                let entry = self.scan_index_entry(scan_number)?;
                // Both are untrusted u64 values read from the file (a
                // RawFileInfo address and a ScanIndexEntry offset); saturate
                // instead of panicking on overflow for a corrupt combination.
                let abs_offset = self.data_addr.saturating_add(entry.offset);
                source.seek(SeekFrom::Start(abs_offset))?;
                let mut r = BinaryReader::new(source);
                ScanDataPacket::read_peaks_only(&mut r)
            }
            ScanDataFormat::FlatV63 => self.read_scan_flat(source, scan_number),
            ScanDataFormat::FlatV66 => self.read_scan_srm_v66(source, scan_number),
            ScanDataFormat::GcV66 => self.read_gc_peaks(source, scan_number),
        }
    }

    /// [`Self::read_peaks_only`], also reporting how a flat-peak (v63) scan's
    /// peak count was settled. Every other format states its peak count and
    /// returns [`PeakCountCheck::Agreed`].
    pub fn read_peaks_only_checked<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<(Vec<Peak>, PeakCountCheck)> {
        use crate::scan_format::ScanDataFormat;
        match self.scan_format {
            ScanDataFormat::FlatV63 => self.read_scan_flat_checked(source, scan_number),
            _ => Ok((
                self.read_peaks_only(source, scan_number)?,
                PeakCountCheck::Agreed,
            )),
        }
    }

    /// Return the scan-parameter record for a given 1-based scan number.
    ///
    /// Returns `None` if the file has no scan-parameter stream or if
    /// `scan_number` is outside the valid scan range.
    pub fn scan_parameters(&self, scan_number: u32) -> Option<&GenericRecord> {
        let first = self.run_header.sample_info.first_scan_number;
        let idx = scan_number.checked_sub(first)? as usize;
        self.scan_parameters.get(idx)
    }

    /// Return a typed view of the scan-parameter record for a given scan.
    ///
    /// This wraps [`Self::scan_parameters`] in a [`ScanParams`] accessor that
    /// provides named, type-safe fields and handles label-name variations
    /// across instrument families.
    pub fn scan_params(&self, scan_number: u32) -> Option<ScanParams<'_>> {
        self.scan_parameters(scan_number).map(ScanParams)
    }

    /// Return the status-log record in effect when `scan_number` was
    /// acquired: the last record on the acquisition's time axis
    /// (`inst_log_time_axis`) whose time is at or before the scan's
    /// start time. `None` if the scan is out of range, precedes the first record,
    /// or the status log was not decoded (see [`Self::status_log_error`]).
    pub fn status_log_record(&self, scan_number: u32) -> Option<&StatusLogRecord> {
        let first = self.run_header.sample_info.first_scan_number;
        let idx = scan_number.checked_sub(first)? as usize;
        let rt = self.scan_index.get(idx)?.start_time;
        let axis = self.inst_log.get(self.inst_log_time_axis.clone())?;
        status_log_at(axis, rt)
    }

    /// The values of [`Self::status_log_record`] for `scan_number`.
    ///
    /// The instrument status log holds instrument-state values
    /// (temperatures, voltages, pressures, etc.) written over time, not one
    /// record per scan.
    pub fn inst_log_record(&self, scan_number: u32) -> Option<&GenericRecord> {
        self.status_log_record(scan_number).map(|rec| &rec.record)
    }

    /// Why the status log could not be decoded, or `None` when it was.
    pub fn status_log_error(&self) -> Option<&str> {
        self.status_log_error.as_deref()
    }

    /// Return a typed [`StatusLogEntry`] view for the given scan number.
    ///
    /// This wraps [`Self::inst_log_record`]; read fields by their
    /// status-log label.
    pub fn status_log_entry(&self, scan_number: u32) -> Option<StatusLogEntry<'_>> {
        self.inst_log_record(scan_number).map(StatusLogEntry)
    }

    /// Return the scan filter string for a given scan (1-based scan number),
    /// or `None` if the scan is out of range.
    ///
    /// Example output: `"FTMS + p NSI Full ms [350.0000-1500.0000]"`.
    ///
    /// See [`crate::scan_filter`] for grammar details.
    pub fn scan_filter(&self, scan_number: u32) -> Option<String> {
        let first = self.run_header.sample_info.first_scan_number;
        let idx = scan_number.checked_sub(first)? as usize;
        let entry = self.scan_index.get(idx)?;

        if self.scan_format == crate::ScanDataFormat::GcV66 {
            return Some(format!(
                "+ c EI Full ms [{:.4}-{:.4}]",
                entry.low_mz, entry.high_mz
            ));
        }

        // SRM files have no scan events; build the filter string from
        // the pre-loaded Q1 and Q3 window maps.
        if self.flat_peaks {
            let q1 = self.srm_q1_by_event.get(&entry.scan_event).copied()?;
            let windows = self.srm_q3_windows.get(&entry.scan_event)?;
            // v63 (TSQ Quantum/Vantage): @cid{CE:.2} after Q1, CE decoded
            // from the transition record. v66 (TSQ Quantiva/Altis): no CE.
            // No ionization token: these files have no scan event, so the
            // ionization byte is not available, matching `build_filter` when
            // ionization is unknown.
            use crate::scan_format::ScanDataFormat;
            let ce_part = if self.scan_format == ScanDataFormat::FlatV63 {
                self.srm_ce_by_event
                    .get(&entry.scan_event)
                    .map(|&ce| format!("@cid{:.2}", ce))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // Format: "+ c SRM ms2 {Q1:.3}{@cidCE} [{lo1:.3}-{hi1:.3}, ...]"
            let mut s = format!("+ c SRM ms2 {:.3}{}", q1, ce_part);
            if !windows.is_empty() {
                s.push(' ');
                s.push('[');
                for (i, (lo, hi)) in windows.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&format!("{:.3}-{:.3}", lo, hi));
                }
                s.push(']');
            }
            return Some(s);
        }

        let event = self.scan_events.get(idx)?;
        // Precursor m/z and activation energy come from the per-scan params
        // table (not the event body) for v66+. Fall back silently if missing.
        let params = self.scan_params(scan_number);
        let precursor = params.as_ref().and_then(|p| p.monoisotopic_mz());
        let energy = params.as_ref().and_then(|p| p.activation_energy());
        // Only a found lock mass renders `lock`. The configured count and an
        // inherited nonzero correction do not (see `scan_filter` module docs).
        let lock_matched = params
            .as_ref()
            .is_some_and(crate::scan_filter::lock_mass_matched);
        Some(crate::scan_filter::build_filter_with_source_cid(
            event,
            entry,
            precursor,
            energy,
            self.source_cid_energy_ev(scan_number),
            lock_matched,
        ))
    }

    /// Source CID energy (eV) from this scan's trailer, or from its explicitly
    /// linked method XML event when the trailer has no source CID energy.
    /// Method values are declared settings, not a decoded source-on flag.
    pub fn source_cid_energy_ev(&self, scan_number: u32) -> Option<f64> {
        self.source_cid_setting(scan_number)
            .map(|(energy, _)| energy)
    }

    /// Provenance of [`Self::source_cid_energy_ev`]: `trailer` or `instrument_method`.
    pub fn source_cid_energy_source(&self, scan_number: u32) -> Option<&'static str> {
        self.source_cid_setting(scan_number)
            .map(|(_, source)| source)
    }

    fn source_cid_setting(&self, scan_number: u32) -> Option<(f64, &'static str)> {
        let params = self.scan_params(scan_number)?;
        if let Some(energy) = params.source_cid_energy_ev() {
            // Do not replace a present but invalid acquisition value with a method setting.
            return (energy.is_finite() && energy >= 0.0).then_some((energy, "trailer"));
        }
        let record = params.record();
        // A malformed source CID field is not evidence that the trailer lacks it.
        if record.get("Source CID eV:").is_some() || record.get("API Source CID Energy:").is_some()
        {
            return None;
        }
        let segment = crate::instrument_method::trailer_id(record, "Scan Segment:")?;
        let event = crate::instrument_method::trailer_id(record, "Scan Event:")?;
        self.source_cid_by_method_event
            .get(&(segment, event))
            .copied()
            .map(|energy| (energy, "instrument_method"))
    }

    /// Return all scan retention times (minutes) in scan order (1-based scan numbers).
    ///
    /// This is equivalent to collecting `scan_index[i].start_time` for every scan.
    /// The returned `Vec` is indexed by `scan_number - first_scan_number`.
    pub fn retention_times(&self) -> Vec<f64> {
        self.scan_index.iter().map(|e| e.start_time).collect()
    }

    /// Return a per-scan chromatogram as `(retention_time_min, tic)` pairs.
    pub fn tic_chromatogram(&self) -> Vec<(f64, f64)> {
        self.scan_index
            .iter()
            .map(|e| (e.start_time, e.total_current))
            .collect()
    }

    /// Return a per-scan base-peak chromatogram as `(retention_time_min, bpi, base_mz)` triples.
    pub fn bpc_chromatogram(&self) -> Vec<(f64, f64, f64)> {
        self.scan_index
            .iter()
            .map(|e| (e.start_time, e.base_intensity, e.base_mz))
            .collect()
    }

    /// Return the instrument method file path or name as stored in the
    /// sequence row. This is the name of the method used during acquisition
    /// (e.g. `"Standard_HCD.meth"`), not the embedded method text.
    ///
    /// See also [`Self::instrument_method_text`] for extracting the embedded
    /// XML/text method body from the file.
    pub fn instrument_method_name(&self) -> &str {
        &self.seq_row.inst_method
    }

    /// Attempt to extract the embedded instrument method text from the RAW file.
    ///
    /// Reads the named UTF-16LE Text streams of an embedded compound method
    /// in directory order, separated by a newline. If no complete set is
    /// readable, falls back to the longest contiguous UTF-16LE fragment
    /// (at least 256 characters). That fragment may end at a sector break.
    /// Returns None when no method is embedded or no text is found.
    ///
    /// # Errors
    ///
    /// An I/O error if the metadata region cannot be read from `source`.
    pub fn instrument_method_text<R: Read + Seek>(&self, source: &mut R) -> Result<Option<String>> {
        Ok(self.method_window(source)?.and_then(|window| {
            crate::instrument_method::method_text(&window)
                .or_else(|| extract_utf16le_text(&window, 256))
        }))
    }

    /// The metadata region that holds the embedded method file, or `None`
    /// when the file has no embedded method.
    fn method_window<R: Read + Seek>(&self, source: &mut R) -> Result<Option<Vec<u8>>> {
        if !self.raw_file_info.preamble.method_file_present {
            return Ok(None);
        }
        // Read metadata region: from byte 0 up to (but not including) scan data.
        // Cap at 4 MB to avoid reading very large files entirely.
        const MAX_WINDOW: u64 = 4 * 1024 * 1024;
        let window_len = MAX_WINDOW.min(self.data_addr) as usize;
        if window_len < 4 {
            return Ok(None);
        }
        source.seek(std::io::SeekFrom::Start(0))?;
        let mut buf = vec![0u8; window_len];
        source.read_exact(&mut buf)?;
        Ok(Some(buf))
    }
}

/// The text that method settings are parsed from: the method XML as the
/// method file's stream holds it, or else the longest block of text, for a
/// region that holds no such stream.
fn method_settings_text(window: &[u8]) -> Option<String> {
    crate::instrument_method::method_xml(window).or_else(|| extract_utf16le_text(window, 256))
}

/// Every contiguous UTF-16LE text block of at least `min_chars` characters in
/// `buf`, at either byte alignment, in file order.
fn utf16le_text_blocks(buf: &[u8], min_chars: usize) -> Vec<String> {
    let mut blocks = Vec::new();
    for alignment in 0..2usize {
        let mut run: Vec<u16> = Vec::new();
        let aligned = buf.get(alignment..).unwrap_or(&[]);
        let units = aligned
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c));
        // The trailing 0 ends the last run.
        for unit in units.chain([0]) {
            if matches!(unit, 0x0009 | 0x000A | 0x000D | 0x0020..=0xFFFD) {
                run.push(unit);
                continue;
            }
            if run.len() >= min_chars {
                // Unpaired surrogates in a text-looking run become U+FFFD.
                blocks.push(String::from_utf16_lossy(&run));
            }
            run.clear();
        }
    }
    blocks
}

/// Scan `buf` for the longest contiguous UTF-16LE text block of at least
/// `min_chars` characters and return it as a String. Returns `None` if no
/// such block exists.
fn extract_utf16le_text(buf: &[u8], min_chars: usize) -> Option<String> {
    if buf.len() < 2 {
        return None;
    }
    let mut best: Option<String> = None;
    let mut best_len = 0usize;

    // Try each even alignment (0 or 1 byte offset from start).
    for alignment in 0..2usize {
        let start = alignment;
        let usable = buf.len().saturating_sub(start);
        let n_units = usable / 2;
        if n_units < min_chars {
            continue;
        }

        let mut run_start = 0usize;
        let mut run_chars: Vec<u16> = Vec::with_capacity(min_chars);

        let flush = |run_chars: &Vec<u16>,
                     run_start: usize,
                     best: &mut Option<String>,
                     best_len: &mut usize| {
            if run_chars.len() >= min_chars {
                if let Ok(s) = String::from_utf16(run_chars) {
                    let _ = run_start; // suppress unused warning
                    if run_chars.len() > *best_len {
                        *best_len = run_chars.len();
                        *best = Some(s);
                    }
                }
            }
        };

        for i in 0..n_units {
            let off = start + i * 2;
            let u = u16::from_le_bytes([buf[off], buf[off + 1]]);
            let is_ok = matches!(u, 0x0009 | 0x000A | 0x000D | 0x0020..=0xFFFD);
            if is_ok {
                run_chars.push(u);
            } else {
                flush(&run_chars, run_start, &mut best, &mut best_len);
                run_start = i + 1;
                run_chars.clear();
            }
        }
        flush(&run_chars, run_start, &mut best, &mut best_len);
    }
    best
}

// -- High-level typed accessor for scan parameters --

/// Typed accessor for a scan's extra parameters (`ScanParams` stream).
///
/// The underlying [`GenericRecord`] stores named fields whose labels vary
/// slightly across Thermo instrument families. This wrapper normalises the
/// most common labels so callers do not need to hard-code instrument-specific
/// strings.
///
/// # Example
/// ```no_run
/// use opentfraw::RawFileReader;
/// let raw = RawFileReader::open_path("experiment.raw").unwrap();
/// if let Some(p) = raw.scan_params(1) {
///     println!("Injection time: {:?} ms", p.ion_injection_time_ms());
///     println!("Charge state:   {:?}", p.charge_state());
/// }
/// ```
pub struct ScanParams<'a>(&'a GenericRecord);

impl<'a> ScanParams<'a> {
    /// Wrap a scan-parameter record, such as one from
    /// [`RawFileReader::scan_parameters`].
    pub fn new(record: &'a GenericRecord) -> Self {
        Self(record)
    }

    /// Return the raw `GenericRecord` for direct field access.
    #[inline]
    pub fn record(&self) -> &GenericRecord {
        self.0
    }

    /// Ion injection / fill time in milliseconds (`"Ion Injection Time (ms):"`).
    pub fn ion_injection_time_ms(&self) -> Option<f64> {
        self.0.get_f64("Ion Injection Time (ms):")
    }

    /// Precursor charge state (0 = unknown / MS1 scan).
    pub fn charge_state(&self) -> Option<i32> {
        self.0
            .get_i32("Charge State:")
            // Some LCQ files use UInt8 for charge state.
            .or_else(|| {
                self.0.get("Charge State:").and_then(|v| match v {
                    GenericValue::UInt8(n) => Some(*n as i32),
                    _ => None,
                })
            })
    }

    /// Monoisotopic precursor m/z (`"Monoisotopic M/Z:"`).
    ///
    /// Returns `None` when the value is absent or zero (no value determined).
    pub fn monoisotopic_mz(&self) -> Option<f64> {
        let v = self.0.get_f64("Monoisotopic M/Z:")?;
        if v > 0.0 {
            Some(v)
        } else {
            None
        }
    }

    /// Number of micro-scans averaged into this scan.
    pub fn micro_scan_count(&self) -> Option<i32> {
        self.0.get_i32("Micro Scan Count:")
    }

    /// Scan number of the master (MS1) scan that triggered this dependent scan.
    /// Returns `None` if this is not a dependent scan.
    pub fn master_scan_number(&self) -> Option<i32> {
        self.0
            .get_i32("Master Scan Number:")
            .or_else(|| self.0.get_i32("Master Index:"))
    }

    /// Orbitrap / FT resolving power (e.g. 60000, 120000).
    pub fn ft_resolution(&self) -> Option<i32> {
        self.orbitrap_resolution()
    }

    /// Compatibility alias for [`Self::number_of_lock_masses`], including its
    /// configured-count fallback. Use [`Self::number_of_matched_lock_masses`]
    /// when only actual matches are wanted.
    pub fn number_of_lm_found(&self) -> Option<i32> {
        self.number_of_lock_masses()
    }

    /// Lock-mass m/z correction applied (ppm).
    pub fn lm_correction_ppm(&self) -> Option<f64> {
        self.lock_mass_correction_ppm()
    }

    /// AGC target fill value (ion count).
    pub fn agc_target(&self) -> Option<i32> {
        self.0.get_i32("AGC Target:")
    }

    /// Whether the scan parameter explicitly reports saturated peaks.
    /// Absence of the Boolean is unknown, not a clean scan.
    pub fn has_saturated_peaks(&self) -> Option<bool> {
        match self.0.get(crate::gc_v66::SATURATION)? {
            GenericValue::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Whether automated gain control (AGC) was active.
    pub fn agc_enabled(&self) -> Option<bool> {
        match self.0.get("AGC:")? {
            GenericValue::Bool(b) => Some(*b),
            GenericValue::String(s) => Some(s.to_ascii_lowercase().contains("on")),
            _ => None,
        }
    }

    /// Elapsed scan time in seconds (Orbitrap instruments only).
    pub fn elapsed_scan_time_s(&self) -> Option<f64> {
        self.0.get_f64("Elapsed Scan Time (sec):")
    }

    /// Maximum allowed ion injection time in milliseconds.
    pub fn max_ion_time_ms(&self) -> Option<f64> {
        self.0.get_f64("Max. Ion Time (ms):")
    }

    /// MSn isolation window width in m/z (`"MS2 Isolation Width:"`).
    pub fn isolation_width_mz(&self) -> Option<f64> {
        self.0.get_f64("MS2 Isolation Width:")
    }

    /// MSn isolation window target m/z (the center of the isolation window).
    ///
    /// Some instruments write this separately from the precursor m/z; when
    /// absent, callers should fall back to [`Self::monoisotopic_mz`] or to
    /// the event's first reaction `precursor_mz`.
    pub fn isolation_target_mz(&self) -> Option<f64> {
        self.0.get_f64("MS2 Isolation Offset:")
    }

    /// Activation energy for the primary activation step, as NCE (normalized
    /// collision energy) or eV.
    ///
    /// Both kinds of value are read from labels stored in the file's scan
    /// parameters. When a scan carries both an NCE label and an eV label,
    /// this reader reports the NCE value; this priority is a project choice.
    /// The eV label is used only when no NCE label is present.
    /// [`Self::activation_energy_is_nce`] says which kind was returned. Zero
    /// is skipped as "not set".
    ///
    /// Label priority:
    /// 1. `"HCD Energy:"` / `"HCD Energy V:"` - NCE, string form
    /// 2. `"HCD Energy eV:"` - eV
    pub fn activation_energy(&self) -> Option<f64> {
        if let Some(v) = self.nce() {
            return Some(v);
        }
        self.0.get_f64("HCD Energy eV:").filter(|&v| v > 0.0)
    }

    /// Whether the value returned by [`Self::activation_energy`] is a normalized
    /// collision energy (NCE, dimensionless %) rather than an absolute eV value.
    ///
    /// Returns `true` when `activation_energy` found a value from an NCE label
    /// (`HCD Energy:` or `HCD Energy V:`). Returns `false` when only the eV
    /// label was present or no energy was found.
    pub fn activation_energy_is_nce(&self) -> bool {
        self.nce().is_some()
    }

    /// The collision energies of a stepped scan, with their unit.
    ///
    /// Public files store a stepped energy as one string listing every step,
    /// separated by commas or spaces: `"29.10,30.00,30.90"` in the NCE label
    /// (PXD027544) or `"25.0,28.0,32.0"` (PXD035500). The NCE labels
    /// (`HCD Energy:`, `HCD Energy V:`) take priority; a string-typed
    /// `HCD Energy eV:` is read only when no NCE label lists steps. Returns
    /// `None` unless the label lists at least two steps and every step is a
    /// finite positive number. A label with one value is read by
    /// [`Self::activation_energy`].
    pub fn collision_energy_steps(&self) -> Option<(Vec<f64>, crate::CollisionEnergyUnit)> {
        let labels = [
            ("HCD Energy:", crate::CollisionEnergyUnit::Nce),
            ("HCD Energy V:", crate::CollisionEnergyUnit::Nce),
            ("HCD Energy eV:", crate::CollisionEnergyUnit::Ev),
        ];
        labels.iter().find_map(|(label, unit)| {
            let steps = parse_energy_steps(self.0.get_string(label)?)?;
            Some((steps, *unit))
        })
    }

    /// First positive NCE value from the string-typed NCE labels.
    fn nce(&self) -> Option<f64> {
        ["HCD Energy:", "HCD Energy V:"].iter().find_map(|label| {
            self.0
                .get_string(label)
                .and_then(|s| s.trim().trim_end_matches('%').parse::<f64>().ok())
                .filter(|&v| v > 0.0)
        })
    }

    /// Selected precursor charge as a one-element list, or `None` when
    /// [`Self::charge_state`] is absent or not positive.
    pub fn possible_charge_states(&self) -> Option<Vec<u32>> {
        self.charge_state()
            .filter(|&c| c > 0)
            .map(|c| vec![c as u32])
    }

    /// FAIMS compensation voltage in V (Orbitrap Fusion/Lumos with FAIMS Pro).
    pub fn faims_cv(&self) -> Option<f64> {
        self.0
            .get_f64("FAIMS CV:")
            .or_else(|| self.0.get_f32("FAIMS CV:").map(f64::from))
    }

    /// Whether FAIMS voltage was active for this scan.
    pub fn faims_voltage_on(&self) -> Option<bool> {
        match self.0.get("FAIMS Voltage On:")? {
            GenericValue::Bool(b) => Some(*b),
            GenericValue::String(s) => Some(s.to_ascii_lowercase().contains("on")),
            _ => None,
        }
    }

    /// S-Lens RF level (V), typically reported on Q Exactive family.
    pub fn s_lens_rf_level(&self) -> Option<f64> {
        self.0.get_f64("S-Lens RF Level:")
    }

    /// AGC fill value (`"AGC Fill:"`).
    pub fn agc_fill(&self) -> Option<f64> {
        self.0.get_f64("AGC Fill:")
    }

    /// Orbitrap analyzer temperature (°C), where available.
    pub fn analyzer_temperature(&self) -> Option<f64> {
        self.0.get_f64("Analyzer Temperature:")
    }

    /// `"PS Inj. Time (ms):"` value in milliseconds.
    pub fn ps_injection_time_ms(&self) -> Option<f64> {
        self.0.get_f64("PS Inj. Time (ms):")
    }

    /// Reagent ion injection time in milliseconds (ETD reagent).
    pub fn reagent_ion_injection_time_ms(&self) -> Option<f64> {
        self.0
            .get_f32("Reagent Ion Injection Time (ms):")
            .map(f64::from)
    }

    /// Whether the reagent AGC was active.
    pub fn reagent_ion_agc(&self) -> Option<bool> {
        match self.0.get("Reagent Ion AGC:")? {
            GenericValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Source CID energy applied in the ion source (eV).
    pub fn source_cid_energy_ev(&self) -> Option<f64> {
        self.0
            .get_f64("Source CID eV:")
            .or_else(|| self.0.get_f32("API Source CID Energy:").map(f64::from))
    }

    /// Dynamic retention time shift in minutes (`"Dynamic RT Shift (min):"`).
    pub fn dynamic_rt_shift_min(&self) -> Option<f64> {
        self.0.get_f64("Dynamic RT Shift (min):")
    }

    /// Lock mass correction applied (ppm) - tries several label variants.
    pub fn lock_mass_correction_ppm(&self) -> Option<f64> {
        self.0
            .get_f64("LM Correction (ppm):")
            .or_else(|| self.0.get_f64("LM m/z-Correction (ppm):"))
    }

    /// Compatibility count: matched lock masses, falling back to the configured
    /// count when the matched-count label is absent or has an unsupported type.
    ///
    /// The two labels describe different quantities. Prefer
    /// [`Self::number_of_matched_lock_masses`] and
    /// [`Self::number_of_configured_lock_masses`] for new code; this accessor
    /// returns whichever of the two labels is present.
    pub fn number_of_lock_masses(&self) -> Option<i32> {
        self.0
            .get_i32("Number of LM Found:")
            .or_else(|| self.0.get_i32("Number of Lock Masses:"))
    }

    /// Number of lock-mass peaks found in this record (`Number of LM Found:`).
    ///
    /// Does not fall back to the configured count. Absent, mistyped, or negative
    /// counts return `None`; zero is preserved. Neither zero nor a positive
    /// count establishes whether a correction was applied to this scan.
    pub fn number_of_matched_lock_masses(&self) -> Option<i32> {
        self.0.get_i32("Number of LM Found:").filter(|&n| n >= 0)
    }

    /// Number of configured lock masses (`Number of Lock Masses:`).
    ///
    /// Does not fall back to the matched count. Absent, mistyped, or negative
    /// counts return `None`; zero is preserved. A configured count does not
    /// establish whether any lock masses matched or correction was applied.
    pub fn number_of_configured_lock_masses(&self) -> Option<i32> {
        self.0.get_i32("Number of Lock Masses:").filter(|&n| n >= 0)
    }

    /// Orbitrap resolution setting (not measured, but requested).
    pub fn orbitrap_resolution(&self) -> Option<i32> {
        self.0
            .get_i32("Orbitrap Resolution:")
            .or_else(|| self.0.get_i32("FT Resolution:"))
    }

    /// SPS (Synchronous Precursor Selection) mass for MS3 channel N (0-based index).
    ///
    /// SPS masses are stored as `"SPS Mass 1:"`, `"SPS Mass 2:"`, ... (1-based).
    pub fn sps_mass(&self, channel: usize) -> Option<f32> {
        let label = format!("SPS Mass {}:", channel + 1);
        self.0.get_f32(&label)
    }

    /// Conversion parameter A (Orbitrap m/z conversion polynomial).
    pub fn conversion_parameter_a(&self) -> Option<f64> {
        self.0.get_f64("Conversion Parameter A:")
    }

    /// Conversion parameter B.
    pub fn conversion_parameter_b(&self) -> Option<f64> {
        self.0.get_f64("Conversion Parameter B:")
    }

    /// Conversion parameter C.
    pub fn conversion_parameter_c(&self) -> Option<f64> {
        self.0.get_f64("Conversion Parameter C:")
    }

    /// `"RawOvFtT:"` value, as stored. Its meaning is not decoded.
    pub fn raw_ovft(&self) -> Option<f64> {
        self.0.get_f64("RawOvFtT:")
    }

    /// `"Error in isotopic envelope fit:"` value, as stored.
    pub fn isotopic_fit_error(&self) -> Option<f64> {
        self.0.get_f64("Error in isotopic envelope fit:")
    }

    /// Scan description string (arbitrary text, set by method or real-time software).
    pub fn scan_description(&self) -> Option<&str> {
        self.0.get_string("Scan Description:")
    }

    /// Multi-inject info string (e.g. `"IT=45 "` for ion-trap fill time).
    pub fn multi_inject_info(&self) -> Option<&str> {
        self.0.get_string("Multi Inject Info:")
    }

    /// HCD energy string - raw value as stored (may be `"28.00"`, `"28%"`, or `"N/A"`).
    pub fn hcd_energy(&self) -> Option<&str> {
        self.0
            .get_string("HCD Energy:")
            .or_else(|| self.0.get_string("HCD Energy V:"))
    }
}

/// The steps listed in a stepped-energy label value, or `None` when it lists
/// fewer than two or any step is not a finite positive number.
fn parse_energy_steps(text: &str) -> Option<Vec<f64>> {
    let steps: Vec<f64> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|part| part.trim().trim_end_matches('%'))
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
        })
        .collect::<Option<_>>()?;
    (steps.len() >= 2).then_some(steps)
}

// -- Status log (instrument log) typed accessor --

/// One instrument status-log record.
#[derive(Debug)]
#[non_exhaustive]
pub struct StatusLogRecord {
    /// Time the record was written, in minutes (same scale as scan start
    /// times).
    pub time: f32,
    /// The record's values, labelled by the status-log header.
    pub record: GenericRecord,
}

/// The instrument-status log entry in effect for a scan.
///
/// The instrument log records instrument-state values (temperatures, voltages,
/// pressures, etc.) over time; a scan sees the last record written at or
/// before its start time. The schema varies across instrument models.
pub struct StatusLogEntry<'a>(&'a GenericRecord);

impl<'a> StatusLogEntry<'a> {
    /// Wrap a status-log record, such as one from
    /// [`RawFileReader::inst_log_record`].
    pub fn new(record: &'a GenericRecord) -> Self {
        Self(record)
    }

    /// Return the raw record for direct field access.
    #[inline]
    pub fn record(&self) -> &GenericRecord {
        self.0
    }

    /// Get any field by name (pass-through to the underlying record).
    pub fn get(&self, label: &str) -> Option<&GenericValue> {
        self.0.get(label)
    }

    /// Get a float64 field by name.
    pub fn get_f64(&self, label: &str) -> Option<f64> {
        self.0.get_f64(label)
    }

    /// Get an int32 field by name.
    pub fn get_i32(&self, label: &str) -> Option<i32> {
        self.0.get_i32(label)
    }

    /// Get a string field by name.
    pub fn get_string(&self, label: &str) -> Option<&str> {
        self.0.get_string(label)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn text_blocks_are_every_utf16le_run_of_enough_characters() {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let mut buf = vec![0x01, 0x00];
        buf.extend(utf16("Collision Energy (%) = 30"));
        buf.extend([0x00, 0x00]);
        buf.extend(utf16("short"));
        buf.extend([0x00, 0x00]);
        buf.extend(utf16("Normalized Coll. Energy: 35.0"));
        // The odd byte alignment reads the same bytes as other characters.
        let blocks = utf16le_text_blocks(&buf, 20);
        assert!(blocks.contains(&"Collision Energy (%) = 30".to_owned()));
        assert!(blocks.contains(&"Normalized Coll. Energy: 35.0".to_owned()));
        assert!(!blocks.iter().any(|b| b == "short"));
    }

    #[test]
    fn energy_steps_need_two_finite_positive_values() {
        use super::parse_energy_steps;
        assert_eq!(
            parse_energy_steps("29.10,30.00,30.90"),
            Some(vec![29.10, 30.00, 30.90])
        );
        assert_eq!(
            parse_energy_steps("27 30 33  "),
            Some(vec![27.0, 30.0, 33.0])
        );
        assert_eq!(parse_energy_steps("25.0, 28.0%"), Some(vec![25.0, 28.0]));
        for text in [
            "", "32.00   ", "N/A", "27,N/A", "27,0", "27,-3", "27,NaN", "27,inf",
        ] {
            assert_eq!(parse_energy_steps(text), None, "{text:?}");
        }
    }

    use super::*;
    use std::io::Cursor;

    fn inst_id_block(model1: &str, model2: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 12];
        bytes.extend(crate::test_util::pascal_string(model1));
        bytes.extend(crate::test_util::pascal_string(model2));
        bytes.extend(crate::test_util::pascal_string("SN01234"));
        bytes
    }

    /// InstID block (12 bytes + 8 strings), status-log header with two
    /// fields, then `times.len()` records; returns the bytes and the header
    /// end offset.
    fn status_log_stream(times: &[f32]) -> (Vec<u8>, u64) {
        use crate::test_util::pascal_string;
        let mut b = vec![0u8; 12];
        for s in ["Model", "Model", "SN1", "1.0", "", "", "", ""] {
            b.extend(pascal_string(s));
        }
        b.extend(2u32.to_le_bytes());
        for (code, label) in [(0xAu32, "Temp (C):"), (0x8, "Count:")] {
            b.extend(code.to_le_bytes());
            b.extend(0u32.to_le_bytes());
            b.extend(pascal_string(label));
        }
        let header_end = b.len() as u64;
        for (i, t) in times.iter().enumerate() {
            b.extend(t.to_le_bytes());
            b.extend((20.0f32 + i as f32).to_le_bytes());
            b.extend((i as i32).to_le_bytes());
        }
        (b, header_end)
    }

    fn decode(
        bytes: Vec<u8>,
        inst_log_addr: u64,
        n: u32,
        error_log_addr: u64,
    ) -> std::result::Result<(GenericDataHeader, Vec<StatusLogRecord>), String> {
        let mut r = BinaryReader::new(Cursor::new(bytes));
        read_status_log(&mut r, 0, inst_log_addr, n, error_log_addr)
    }

    #[test]
    fn status_log_decodes_time_and_fields() {
        let (bytes, header_end) = status_log_stream(&[0.5, 1.0, 1.5]);
        let end = bytes.len() as u64;
        let (header, records) = decode(bytes, header_end, 3, end).unwrap();
        assert_eq!(header.fields.len(), 2);
        assert_eq!(records.len(), 3);
        assert_eq!(records[1].time, 1.0);
        assert_eq!(records[1].record.get_f32("Temp (C):"), Some(21.0));
        assert_eq!(records[2].record.get_i32("Count:"), Some(2));
    }

    #[test]
    fn status_log_with_no_records_is_valid() {
        let (bytes, header_end) = status_log_stream(&[]);
        let (header, records) = decode(bytes, header_end, 0, header_end).unwrap();
        assert_eq!(header.fields.len(), 2);
        assert!(records.is_empty());
    }

    #[test]
    fn status_log_header_not_ending_at_record_address_is_an_error() {
        let (bytes, header_end) = status_log_stream(&[0.5]);
        let end = bytes.len() as u64;
        let err = decode(bytes, header_end + 4, 1, end).unwrap_err();
        assert!(err.contains("status-log header ends at"), "{err}");
    }

    #[test]
    fn status_log_records_not_ending_at_error_log_is_an_error() {
        // The run header claims one record fewer than the stream holds.
        let (bytes, header_end) = status_log_stream(&[0.5, 1.0]);
        let end = bytes.len() as u64;
        let err = decode(bytes, header_end, 1, end).unwrap_err();
        assert!(err.contains("but the error log starts at"), "{err}");
    }

    #[test]
    fn status_log_without_header_is_an_error() {
        let mut bytes = status_log_stream(&[]).0;
        bytes.truncate(bytes.len() - 40);
        bytes.extend([0xFFu8; 64]);
        let err = decode(bytes, 0, 0, 0).unwrap_err();
        assert!(err.contains("status-log header"), "{err}");
    }

    #[test]
    fn status_log_truncated_records_are_an_error() {
        let (mut bytes, header_end) = status_log_stream(&[0.5, 1.0]);
        bytes.truncate(bytes.len() - 2);
        let err = decode(bytes, header_end, 2, 0).unwrap_err();
        assert!(err.contains("status-log records"), "{err}");
    }

    #[test]
    fn status_log_non_finite_time_is_an_error() {
        let (bytes, header_end) = status_log_stream(&[0.5, f32::NAN]);
        let end = bytes.len() as u64;
        assert!(decode(bytes, header_end, 2, end).is_err());
    }

    fn records_at(times: &[f32]) -> Vec<StatusLogRecord> {
        times
            .iter()
            .map(|&time| StatusLogRecord {
                time,
                record: GenericRecord { values: Vec::new() },
            })
            .collect()
    }

    #[test]
    fn time_axis_is_whole_log_when_times_never_decrease() {
        assert_eq!(
            status_log_time_axis(&records_at(&[0.1, 0.2, 0.2, 0.3])),
            0..4
        );
        assert_eq!(status_log_time_axis(&[]), 0..0);
    }

    #[test]
    fn time_axis_skips_block_written_on_an_earlier_clock() {
        // A pre-acquisition block (60..72) then the acquisition (0..100).
        let log = records_at(&[60.0, 66.0, 72.0, 0.01, 25.0, 50.0, 75.0, 100.0]);
        assert_eq!(status_log_time_axis(&log), 3..8);
    }

    #[test]
    fn time_axis_skips_trailing_zero_time_record() {
        let log = records_at(&[0.1, 48.0, 96.0, 0.0]);
        assert_eq!(status_log_time_axis(&log), 0..3);
    }

    #[test]
    fn scan_sees_last_record_at_or_before_its_time() {
        let log = records_at(&[1.0, 2.0, 3.0]);
        let at = |rt| status_log_at(&log, rt).map(|r| r.time);
        assert_eq!(at(0.5), None);
        assert_eq!(at(1.0), Some(1.0));
        assert_eq!(at(2.5), Some(2.0));
        assert_eq!(at(99.0), Some(3.0));
        // A scan time equal to a record time after f32 rounding matches it.
        let log = records_at(&[6.602_834_5]);
        assert!(status_log_at(&log, 6.602_834_5_f64).is_some());
    }

    #[test]
    fn inst_id_models_prefer_second_string() {
        let mut bytes = vec![0xAAu8; 8];
        bytes.extend(inst_id_block("", "Orbitrap Exploris 120"));
        let mut r = BinaryReader::new(Cursor::new(bytes));
        let models = read_inst_id_models(&mut r, 8).unwrap();
        assert_eq!(models, ["Orbitrap Exploris 120", ""]);
    }

    #[test]
    fn inst_id_models_reject_implausible_length() {
        let mut bytes = vec![0u8; 12];
        bytes.extend_from_slice(&100_000u32.to_le_bytes());
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(read_inst_id_models(&mut r, 0).unwrap().is_empty());
    }

    // Regression tests for a fuzzer-found crash: with `first_scan = 0` and
    // `last_scan = u32::MAX`, the old `last_scan - first_scan + 1`
    // computation overflowed u32 and panicked under debug assertions.
    #[test]
    fn compute_num_scans_normal_range() {
        assert_eq!(compute_num_scans(1, 5), 5);
        assert_eq!(compute_num_scans(1, 1), 1);
    }

    #[test]
    fn compute_num_scans_last_before_first_is_zero() {
        assert_eq!(compute_num_scans(10, 3), 0);
    }

    #[test]
    fn saturation_requires_a_recorded_boolean() {
        for (value, expected) in [
            (GenericValue::Bool(true), Some(true)),
            (GenericValue::Bool(false), Some(false)),
            (GenericValue::Int8(1), None),
        ] {
            let record = GenericRecord::new(vec![("Scan Has Saturated Peaks:".into(), value)]);
            assert_eq!(ScanParams(&record).has_saturated_peaks(), expected);
        }
        let empty = GenericRecord::new(vec![]);
        assert_eq!(ScanParams(&empty).has_saturated_peaks(), None);
    }

    #[test]
    fn compute_num_scans_saturates_instead_of_overflowing() {
        assert_eq!(compute_num_scans(0, u32::MAX), u32::MAX);
        assert_eq!(compute_num_scans(u32::MAX, u32::MAX), 1);
    }

    // Regression test for a second fuzzer-found crash: `data_addr +
    // entry.offset` (both untrusted u64 values) overflowed and panicked for
    // a crafted combination near u64::MAX.
    #[test]
    fn saturating_add_of_addr_and_offset_does_not_panic() {
        let data_addr = u64::MAX - 5;
        let offset = 100u64;
        assert_eq!(data_addr.saturating_add(offset), u64::MAX);
    }

    // Regression test for a third fuzzer-found crash: `read_scan` /
    // `read_scan_flat` / `read_scan_srm_v66` / `read_peaks_only` computed
    // `scan_number - first_scan_number` directly, which underflowed (and
    // panicked under debug assertions) whenever a requested `scan_number`
    // fell below the file's declared `first_scan_number` - reachable simply
    // by asking for an out-of-range scan on a file with a large
    // `first_scan_number`.
    #[test]
    fn scan_number_to_index_normal_case() {
        assert_eq!(scan_number_to_index(5, 1), Some(4));
        assert_eq!(scan_number_to_index(1, 1), Some(0));
    }

    #[test]
    fn scan_number_to_index_below_first_scan_is_none_not_a_panic() {
        assert_eq!(scan_number_to_index(0, 5), None);
        assert_eq!(scan_number_to_index(0, u32::MAX), None);
    }

    #[test]
    fn read_bytes_returns_requested_slice() {
        let mut r = BinaryReader::new(Cursor::new(vec![1, 2, 3, 4, 5]));
        assert_eq!(r.read_bytes(3).unwrap(), vec![1, 2, 3]);
        assert_eq!(r.read_bytes(2).unwrap(), vec![4, 5]);
    }

    #[test]
    fn read_bytes_past_end_is_eof_not_a_huge_allocation() {
        let mut r = BinaryReader::new(Cursor::new(vec![1u8, 2, 3]));
        let err = r.read_bytes(10).unwrap_err();
        assert!(matches!(err, Error::AllocationTooLarge { .. }));
    }

    #[test]
    fn read_bytes_rejects_implausible_declared_length() {
        // A corrupt/crafted file declaring an enormous length must be
        // rejected before any allocation is attempted, not after.
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 16]));
        let err = r.read_bytes(1_usize << 40).unwrap_err();
        match err {
            Error::AllocationTooLarge {
                requested,
                available,
                ..
            } => {
                assert_eq!(requested, 1u64 << 40);
                assert_eq!(available, 16);
            }
            other => panic!("expected AllocationTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn check_count_allows_exact_fit() {
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 16]));
        assert!(r.check_count(2, 8).is_ok());
    }

    #[test]
    fn check_count_rejects_when_short_by_one_byte() {
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 15]));
        assert!(r.check_count(2, 8).is_err());
    }

    #[test]
    fn check_count_accounts_for_current_position() {
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 16]));
        r.skip(10).unwrap();
        // Only 6 bytes remain; asking for 1 item of 8 bytes must fail.
        assert!(r.check_count(1, 8).is_err());
        assert!(r.check_count(1, 6).is_ok());
    }

    #[test]
    fn check_count_saturates_instead_of_overflowing() {
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 4]));
        // count * min_item_bytes would overflow a u64 multiply; this must
        // not panic and must still be reported as too large.
        assert!(r.check_count(u64::MAX, u64::MAX).is_err());
    }

    #[test]
    fn length_is_cached_across_calls() {
        let mut r = BinaryReader::new(Cursor::new(vec![0u8; 100]));
        assert_eq!(r.length().unwrap(), 100);
        r.skip(50).unwrap();
        // Still reports the whole-stream length, not affected by position.
        assert_eq!(r.length().unwrap(), 100);
    }

    #[test]
    fn pascal_string_with_implausible_char_count_is_rejected_before_allocating() {
        let mut bytes = u32::MAX.to_le_bytes().to_vec(); // char_count
        bytes.extend_from_slice(&[0u8; 8]); // far short of the declared length
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(r.read_pascal_string().is_err());
    }

    fn source_energies(text: &str) -> Vec<((u16, u16), f64)> {
        crate::instrument_method::source_cid_settings(text)
            .into_iter()
            .collect()
    }

    /// The layout of the method file behind issue #57. The document is one
    /// code unit longer than nine sectors, so its closing `>` is alone in a
    /// sector that lies after a directory sector.
    #[test]
    fn method_settings_survive_a_fragmented_stream() {
        let document = crate::test_util::method_document(&["20", "20"], 9 * 256 + 1);
        let mut window = vec![0u8; 1356];
        window.extend(crate::test_util::fragmented_method_file(&document, &[]));

        // The text scan ends at the break in the chain and runs on into the
        // directory sector, so what it returns is not a document.
        let scanned = extract_utf16le_text(&window, 256).unwrap();
        assert!(scanned.ends_with("</InstrumentSetupMethodAuditData"));
        assert!(source_energies(&scanned).is_empty());

        let text = method_settings_text(&window).unwrap();
        assert_eq!(text, document);
        assert_eq!(source_energies(&text), [((1, 1), 20.0), ((1, 2), 20.0)]);
    }

    /// A document that ends inside its last sector, with bytes of an earlier,
    /// longer document left after its recorded end.
    #[test]
    fn method_settings_stop_at_the_recorded_stream_length() {
        let document = crate::test_util::method_document(&["20"], 9 * 256 - 5);
        let mut file = crate::test_util::CompoundFileBuilder::new(3);
        file.directory_sector();
        let data = crate::test_util::utf16(&document);
        let sectors = file.sectors(&data, &crate::test_util::utf16("thod>"));
        file.stream("Data", sectors[0], data.len() as u64);
        let window = file.build();

        let scanned = extract_utf16le_text(&window, 256).unwrap();
        assert!(scanned.ends_with("</InstrumentSetupMethod>thod>"));
        assert!(source_energies(&scanned).is_empty());

        let text = method_settings_text(&window).unwrap();
        assert_eq!(text, document);
        assert_eq!(source_energies(&text), [((1, 1), 20.0)]);
    }

    /// A region with no compound file keeps the text scan.
    #[test]
    fn method_settings_fall_back_to_the_text_scan() {
        let document = crate::test_util::method_document(&["35.5"], 400);
        let mut window = vec![0u8; 1356];
        window.extend(crate::test_util::utf16(&document));
        window.extend([0u8; 64]);
        assert_eq!(method_settings_text(&window).unwrap(), document);
        assert_eq!(
            source_energies(&method_settings_text(&window).unwrap()),
            [((1, 1), 35.5)]
        );
        assert_eq!(method_settings_text(&[0u8; 2048]), None);
    }

    #[test]
    fn utf16_fixed_strips_null_padding() {
        let mut bytes = Vec::new();
        for u in "hi".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0, 0, 0]); // null padding
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(r.read_utf16_fixed(8).unwrap(), "hi");
    }

    #[test]
    fn windows_filetime_zero_is_zero() {
        let bytes = 0u64.to_le_bytes().to_vec();
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(r.read_windows_filetime().unwrap(), 0.0);
    }
}

#[cfg(test)]
mod dia_layout_tests {
    use super::*;
    use std::io::Cursor;

    pub(super) fn events(levels: &[u8], primary_body: usize, dependent_body: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (index, &level) in levels.iter().enumerate() {
            let body_size = if level == 1 {
                primary_body
            } else {
                dependent_body
            };
            let mut preamble = vec![0u8; 136];
            preamble[..4].copy_from_slice(&[1, 1, 2, 1]);
            preamble[4] = 1;
            preamble[6] = level;
            preamble[11] = 5;
            preamble[40] = 4;
            bytes.extend(preamble);
            let mut body = vec![0u8; body_size];
            if level > 1 {
                body[..4].copy_from_slice(&1u32.to_le_bytes());
                body[4..12].copy_from_slice(&(350.0 + index as f64).to_le_bytes());
                body[12..20].copy_from_slice(&3.0f64.to_le_bytes());
                body[20..28].copy_from_slice(&32.0f64.to_le_bytes());
            }
            let fc = match body_size {
                96 => 8,
                136 | 152 => 64,
                208 => 120,
                _ => unreachable!(),
            };
            body[fc..fc + 8].copy_from_slice(&200.0f64.to_le_bytes());
            body[fc + 8..fc + 16].copy_from_slice(&2000.0f64.to_le_bytes());
            bytes.extend(body);
        }
        bytes
    }

    #[test]
    fn lumos_dia_layout_keeps_every_window_aligned() {
        let levels = [1, 2, 2, 2, 2];
        let bytes = events(&levels, 96, 152);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        // Both aggregate equations fit this stream, but only 232/288 aligns.
        assert_eq!(
            known_v66_body_sizes(&mut r, 5, end).unwrap(),
            Some((96, 152))
        );
        assert_eq!(r.position(), 0);
        for (index, level) in levels.into_iter().enumerate() {
            let event = ScanEvent::read(&mut r, 66, 96, 152).unwrap();
            assert_eq!(event.preamble.bytes[6], level);
            if level == 2 {
                assert_eq!(event.reactions.len(), 1);
                assert_eq!(event.reactions[0].precursor_mz, 350.0 + index as f64);
            }
        }
        assert_eq!(r.position(), end);
    }

    #[test]
    fn eclipse_variable_layout_stays_232_344() {
        let bytes = events(&[1, 2, 2, 3, 2], 96, 208);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            known_v66_body_sizes(&mut r, 5, end).unwrap(),
            Some((96, 208))
        );
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn variable_layout_is_not_mistaken_for_uniform_when_average_is_integral() {
        let bytes = events(&[1, 2], 96, 152);
        let end = bytes.len() as u64;
        assert_eq!(end % 2, 0);
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            known_v66_body_sizes(&mut r, 2, end).unwrap(),
            Some((96, 152))
        );
    }

    #[test]
    fn q_exactive_uniform_layout_is_not_reinterpreted_as_variable() {
        let bytes = events(&[1, 2, 2, 2, 2, 2, 2], 136, 136);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(known_v66_body_sizes(&mut r, 7, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn truncated_stream_cannot_validate_a_layout() {
        let mut bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        bytes.pop();
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 5, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn undefined_scan_type_does_not_validate_accidental_body_bytes() {
        let mut bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        bytes[232 + 288 + 7] = crate::ScanType::Undefined as u8;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 5, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn count_and_end_must_match_the_complete_stream() {
        let bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 4, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }
}

#[cfg(test)]
mod named_event_tests {
    use super::*;
    use crate::test_util::utf16;
    use std::io::Cursor;

    // An Exploris-style record: a 136-byte preamble, a 136-byte body whose
    // last u32 counts the UTF-16 characters of `name`, then the name.
    fn record(level: u8, index: usize, name: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 136];
        bytes[..4].copy_from_slice(&[1, 1, 0, 0]);
        bytes[4] = 1;
        bytes[5] = 1;
        bytes[6] = level;
        bytes[11] = 5;
        bytes[40] = 4;
        let mut body = vec![0u8; 136];
        body[..4].copy_from_slice(&1u32.to_le_bytes());
        if level > 1 {
            body[4..12].copy_from_slice(&(300.0 + index as f64).to_le_bytes());
            body[20..28].copy_from_slice(&30.0f64.to_le_bytes());
        }
        body[64..72].copy_from_slice(&50.0f64.to_le_bytes());
        body[72..80].copy_from_slice(&(500.0 + index as f64).to_le_bytes());
        body[80..84].copy_from_slice(&2u32.to_le_bytes());
        body[84..92].copy_from_slice(&(index as f64).to_le_bytes());
        body[92..100].copy_from_slice(&1.5f64.to_le_bytes());
        let name = utf16(name);
        body[132..136].copy_from_slice(&(name.len() as u32 / 2).to_le_bytes());
        bytes.extend(body);
        bytes.extend(name);
        bytes
    }

    fn stream(records: &[(u8, &str)]) -> Vec<u8> {
        records
            .iter()
            .enumerate()
            .flat_map(|(index, &(level, name))| record(level, index, name))
            .collect()
    }

    // Full MS events carry no name; targeted-MS2 events carry 7 to 9 characters.
    const MIXED: [(u8, &str); 7] = [
        (1, ""),
        (2, "target1"),
        (2, "target02"),
        (2, "target003"),
        (1, ""),
        (2, "target003"),
        (2, "target1"),
    ];

    #[test]
    fn mixed_named_records_decode_at_their_own_offsets() {
        let bytes = stream(&MIXED);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        // 272, 286, 288, 290, 272, 290 and 286 bytes: no single size fits.
        assert_ne!(end % MIXED.len() as u64, 0);
        let sizes = v66_body_sizes(&mut r, MIXED.len() as u32, end, 136).unwrap();
        let bodies = vec![136, 150, 152, 154, 136, 154, 150];
        assert_eq!(sizes, V66BodySizes::PerRecord(bodies.clone()));
        assert_eq!(r.position(), 0);
        for (index, (&(level, _), body)) in MIXED.iter().zip(bodies).enumerate() {
            let event = ScanEvent::read(&mut r, 66, body, body).unwrap();
            assert_eq!(event.preamble.bytes[6], level);
            assert_eq!(event.preamble.bytes[40], 4);
            if level == 2 {
                assert_eq!(event.reactions.len(), 1);
                assert_eq!(event.reactions[0].precursor_mz, 300.0 + index as f64);
                assert_eq!(event.reactions[0].energy, 30.0);
            } else {
                assert!(event.reactions.is_empty());
            }
            assert_eq!(event.fraction_collectors.len(), 1);
            assert_eq!(event.fraction_collectors[0].low_mz, 50.0);
            assert_eq!(event.fraction_collectors[0].high_mz, 500.0 + index as f64);
            assert_eq!(event.coefficients, vec![index as f64, 1.5]);
        }
        assert_eq!(r.position(), end);
    }

    #[test]
    fn named_walk_precedes_an_evenly_dividing_stream() {
        // 272 + 290 + 272 + 290 = 4 * 281: the uniform size would be wrong.
        let records = [(1, ""), (2, "target003"), (1, ""), (2, "target003")];
        let bytes = stream(&records);
        let end = bytes.len() as u64;
        assert_eq!(end, 4 * 281);
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            v66_body_sizes(&mut r, 4, end, 136).unwrap(),
            V66BodySizes::PerRecord(vec![136, 154, 136, 154])
        );
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn walk_is_not_used_unless_it_ends_at_the_stream_end() {
        let bytes = stream(&MIXED);
        let records_end = bytes.len() as u64;
        let n = MIXED.len() as u32;

        // Bytes after the last record.
        let mut padded = bytes.clone();
        padded.extend([0u8; 2]);
        let end = padded.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(padded));
        assert_eq!(named_v66_body_sizes(&mut r, n, end).unwrap(), None);
        assert_eq!(r.position(), 0);
        // The stream-length inference is left to decide, as before.
        assert!(matches!(
            v66_body_sizes(&mut r, n, end, 136).unwrap(),
            V66BodySizes::ByLevel(..)
        ));

        // A stream that ends inside the last name.
        let mut r = BinaryReader::new(Cursor::new(bytes.clone()));
        assert_eq!(
            named_v66_body_sizes(&mut r, n, records_end - 2).unwrap(),
            None
        );
        assert_eq!(r.position(), 0);

        // One record fewer than the stream holds.
        let mut r = BinaryReader::new(Cursor::new(bytes.clone()));
        assert_eq!(
            named_v66_body_sizes(&mut r, n - 1, records_end).unwrap(),
            None
        );

        // A stream that claims one more record than the input holds.
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            named_v66_body_sizes(&mut r, n + 1, records_end + 272).unwrap(),
            None
        );
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn records_without_names_keep_the_uniform_size() {
        let bytes = stream(&[(1, ""), (2, ""), (2, ""), (1, "")]);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(named_v66_body_sizes(&mut r, 4, end).unwrap(), None);
        assert_eq!(
            v66_body_sizes(&mut r, 4, end, 136).unwrap(),
            V66BodySizes::ByLevel(136, 136)
        );
    }

    #[test]
    fn implausible_preamble_stops_the_walk() {
        let mut bytes = stream(&MIXED);
        let end = bytes.len() as u64;
        // The third record starts after 272 + 286 bytes; give it no analyzer.
        bytes[272 + 286 + 40] = 9;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(named_v66_body_sizes(&mut r, 7, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn implausible_counts_are_rejected() {
        let mut bytes = stream(&MIXED);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes.clone()));
        assert_eq!(named_v66_body_sizes(&mut r, u32::MAX, end).unwrap(), None);

        // The second record's character count, at the end of its fixed body.
        bytes[272 + 268..272 + 272].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(named_v66_body_sizes(&mut r, 7, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn tribrid_layouts_are_tried_first() {
        let bytes = super::dia_layout_tests::events(&[1, 2, 2, 3, 2], 96, 208);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            v66_body_sizes(&mut r, 5, end, 136).unwrap(),
            V66BodySizes::ByLevel(96, 208)
        );
    }
}

#[cfg(test)]
mod counted_event_tests {
    use super::*;
    use crate::test_util::utf16;
    use std::io::Cursor;

    // A Q Exactive / Exploris record: a 136-byte preamble, then a body of
    // `fixed_body + 56 * (precursors - 1)` bytes holding the reaction count,
    // the 56-byte reactions, a u32, the acquisition window, two coefficients
    // and, as the last u32, the character count of `name`; then the name.
    fn record(fixed_body: usize, level: u8, index: usize, precursors: u32, name: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 136];
        bytes[..4].copy_from_slice(&[1, 0, 2, 1]);
        bytes[4] = 1;
        bytes[5] = 1;
        bytes[6] = level;
        bytes[11] = 5;
        bytes[24] = 1;
        bytes[40] = 4;
        let n = precursors as usize;
        let mut body = vec![0u8; fixed_body + 56 * (n - 1)];
        body[..4].copy_from_slice(&precursors.to_le_bytes());
        for k in 0..n {
            let off = 4 + 56 * k;
            let mz = 400.0 + 10.0 * index as f64 + k as f64;
            body[off..off + 8].copy_from_slice(&mz.to_le_bytes());
            body[off + 8..off + 16].copy_from_slice(&1.6f64.to_le_bytes());
            body[off + 16..off + 24].copy_from_slice(&28.0f64.to_le_bytes());
        }
        let fc = 8 + 56 * n;
        body[fc - 4..fc].copy_from_slice(&1u32.to_le_bytes());
        body[fc..fc + 8].copy_from_slice(&110.0f64.to_le_bytes());
        body[fc + 8..fc + 16].copy_from_slice(&(1000.0 + index as f64).to_le_bytes());
        body[fc + 16..fc + 20].copy_from_slice(&2u32.to_le_bytes());
        body[fc + 20..fc + 28].copy_from_slice(&(index as f64).to_le_bytes());
        body[fc + 28..fc + 36].copy_from_slice(&1.5f64.to_le_bytes());
        let name = utf16(name);
        let count_at = body.len() - 4;
        body[count_at..].copy_from_slice(&(name.len() as u32 / 2).to_le_bytes());
        bytes.extend(body);
        bytes.extend(name);
        bytes
    }

    fn stream(fixed_body: usize, records: &[(u8, u32, &str)]) -> Vec<u8> {
        records
            .iter()
            .enumerate()
            .flat_map(|(index, &(level, n, name))| record(fixed_body, level, index, n, name))
            .collect()
    }

    // An MS1 event, then targeted MS2 events with one to three precursors.
    const MULTIPLEXED: [(u8, u32, &str); 6] = [
        (1, 1, ""),
        (2, 1, ""),
        (2, 2, ""),
        (2, 2, ""),
        (2, 3, ""),
        (2, 1, ""),
    ];

    #[test]
    fn multiplexed_records_decode_every_precursor() {
        let bytes = stream(144, &MULTIPLEXED);
        let end = bytes.len() as u64;
        // 280, 280, 336, 336, 392 and 280 bytes: no single size fits.
        assert_ne!(end % MULTIPLEXED.len() as u64, 0);
        let mut r = BinaryReader::new(Cursor::new(bytes));
        let bodies = vec![144, 144, 200, 200, 256, 144];
        assert_eq!(
            v66_body_sizes(&mut r, 6, end, 136).unwrap(),
            V66BodySizes::Counted(bodies.clone())
        );
        assert_eq!(r.position(), 0);
        for (index, (&(level, n, _), body)) in MULTIPLEXED.iter().zip(bodies).enumerate() {
            let event = ScanEvent::read_counted_v66(&mut r, body).unwrap();
            assert_eq!(event.preamble.bytes[6], level);
            if level == 1 {
                assert!(event.reactions.is_empty());
            } else {
                let precursors: Vec<f64> =
                    event.reactions.iter().map(|rx| rx.precursor_mz).collect();
                let expected: Vec<f64> = (0..n)
                    .map(|k| 400.0 + 10.0 * index as f64 + f64::from(k))
                    .collect();
                assert_eq!(precursors, expected);
                assert!(event.reactions.iter().all(|rx| rx.energy == 28.0));
            }
            assert_eq!(event.fraction_collectors.len(), 1);
            assert_eq!(event.fraction_collectors[0].low_mz, 110.0);
            assert_eq!(event.fraction_collectors[0].high_mz, 1000.0 + index as f64);
            assert_eq!(event.coefficients, vec![index as f64, 1.5]);
        }
        assert_eq!(r.position(), end);
    }

    #[test]
    fn counted_event_rejects_an_invalid_precursor() {
        for bad in [f64::NAN, -1.0] {
            let mut bytes = record(144, 2, 0, 2, "");
            // The second reaction's m/z: 136-byte preamble, 4-byte count, one
            // 56-byte reaction.
            bytes[196..204].copy_from_slice(&bad.to_le_bytes());
            let mut r = BinaryReader::new(Cursor::new(bytes));
            match ScanEvent::read_counted_v66(&mut r, 200) {
                Err(Error::InvalidPrecursorMz { offset, .. }) => assert_eq!(offset, 196),
                other => panic!("expected InvalidPrecursorMz, got {other:?}"),
            }
        }
    }

    #[test]
    fn counted_walk_covers_exploris_bodies_and_names() {
        let records = [(1, 1, ""), (2, 2, "target1"), (2, 1, "")];
        let bytes = stream(136, &records);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        // The named walk does not land: the second record is 56 bytes longer
        // than its name accounts for.
        assert_eq!(named_v66_body_sizes(&mut r, 3, end).unwrap(), None);
        assert_eq!(
            v66_body_sizes(&mut r, 3, end, 136).unwrap(),
            V66BodySizes::Counted(vec![136, 136 + 56 + 14, 136])
        );
        r.seek_to(272).unwrap();
        let event = ScanEvent::read_counted_v66(&mut r, 206).unwrap();
        assert_eq!(event.reactions.len(), 2);
        assert_eq!(event.fraction_collectors[0].high_mz, 1001.0);
    }

    #[test]
    fn counted_walk_precedes_an_evenly_dividing_stream() {
        // 280 + 336 + 336 + 280 = 4 * 308: the uniform size would be wrong.
        let bytes = stream(144, &[(2, 1, ""), (2, 2, ""), (2, 2, ""), (2, 1, "")]);
        let end = bytes.len() as u64;
        assert_eq!(end, 4 * 308);
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            v66_body_sizes(&mut r, 4, end, 136).unwrap(),
            V66BodySizes::Counted(vec![144, 200, 200, 144])
        );
    }

    #[test]
    fn single_reaction_streams_keep_the_uniform_size() {
        let bytes = stream(144, &[(1, 1, ""), (2, 1, ""), (2, 1, "")]);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(counted_v66_body_sizes(&mut r, 3, end).unwrap(), None);
        assert_eq!(
            v66_body_sizes(&mut r, 3, end, 136).unwrap(),
            V66BodySizes::ByLevel(144, 144)
        );
    }

    #[test]
    fn counted_walk_is_not_used_unless_it_ends_at_the_stream_end() {
        let mut bytes = stream(144, &MULTIPLEXED);
        bytes.extend([0u8; 8]);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(counted_v66_body_sizes(&mut r, 6, end).unwrap(), None);
        assert_eq!(r.position(), 0);
        assert!(matches!(
            v66_body_sizes(&mut r, 6, end, 136).unwrap(),
            V66BodySizes::ByLevel(..)
        ));
    }

    #[test]
    fn records_without_a_reaction_stop_the_walk() {
        let mut bytes = stream(144, &MULTIPLEXED);
        let end = bytes.len() as u64;
        // The second record (after 280 bytes, one reaction) claims none.
        bytes[280 + 136..280 + 140].copy_from_slice(&0u32.to_le_bytes());
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(counted_v66_body_sizes(&mut r, 6, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn implausible_reaction_counts_are_rejected() {
        let mut bytes = stream(144, &MULTIPLEXED);
        let end = bytes.len() as u64;
        bytes[560 + 136..560 + 140].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(counted_v66_body_sizes(&mut r, 6, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }
}
