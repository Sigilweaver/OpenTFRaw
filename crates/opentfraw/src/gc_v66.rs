//! TSQ 8000 Evo v66. See the five paired methods in Zenodo 6559101.
//! A cumulative offset locates the footer, not the first peak. Both full
//! scans and timed SRM have this layout, so check the method independently.
use crate::error::{Error, Result};
use crate::generic_data::{GenericDataDescriptor, GenericDataHeader};
use crate::reader::BinaryReader;
use crate::scan_data::Peak;
use crate::scan_index::ScanIndexEntry;
use crate::types::GenericType;
use std::io::{Read, Seek};

const FOOTER: u64 = 56;
pub(crate) const SATURATION: &str = "Scan Has Saturated Peaks:";

/// The general GDH search needs two named fields to distinguish a schema
/// from the error-log gap. For a one-byte tail require a unique, exact
/// one-field schema before the index. Do not relax the general heuristic.
pub(crate) fn saturation_header(bytes: &[u8]) -> Option<GenericDataHeader> {
    let mut tag = [1u32, GenericType::BoolYesNo as u32, 0, 25]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    tag.extend(SATURATION.encode_utf16().flat_map(u16::to_le_bytes));
    let mut matches = bytes.windows(tag.len()).filter(|w| *w == tag);
    matches.next()?;
    matches.next().is_none().then(|| GenericDataHeader {
        fields: vec![GenericDataDescriptor {
            field_type: GenericType::BoolYesNo,
            length: 0,
            label: SATURATION.to_owned(),
        }],
    })
}

fn full_scan_range(text: &str) -> Option<(f64, f64)> {
    let lines: Vec<_> = text.split(['\r', '\n', '\0']).map(str::trim).collect();
    if lines
        .iter()
        .any(|s| s.starts_with("Timed Scan Type:") || s.starts_with("SRM/SIM Time:"))
        || !lines
            .iter()
            .copied()
            .filter(|s| s.starts_with("Scan #"))
            .eq(["Scan #1"])
    {
        return None;
    }
    let field = |key: &str| {
        let mut values = lines
            .iter()
            .filter_map(|s| s.strip_prefix(key)?.strip_prefix(':').map(str::trim));
        let v = values.next()?;
        values.all(|other| other == v).then_some(v)
    };
    let number = |name, unit| {
        let value = field(name)?
            .strip_suffix(unit)?
            .trim()
            .parse::<f64>()
            .ok()?;
        (value.is_finite() && value > 0.0).then_some(value)
    };
    if field("Ionization mode")? != "EI"
        || field("Ion polarity")? != "Positive"
        || field("Data type")? != "Centroid"
    {
        return None;
    }
    // A Q1 or Q3 full scan runs without collision gas, with the other
    // quadrupole passing all ions (RF only). Product, precursor and neutral
    // loss scans need both quadrupoles resolving, so they must not reach MS1.
    let rf_only = |key| match field(key)? {
        "True" => Some(true),
        "False" => Some(false),
        _ => None,
    };
    if field("Use Collision Gas")? != "No" || rf_only("Is Q1 RF only")? == rf_only("Is Q3 RF only")?
    {
        return None;
    }
    number("Scan time", "sec")?;
    let low = number("Start mass", "amu")?;
    let high = number("End mass", "amu")?;
    (low < high && low.fract() == 0.0 && high.fract() == 0.0).then_some((low, high))
}

pub(crate) fn verify_full_scan(
    window: &[u8],
    scans: &[ScanIndexEntry],
    data: u64,
    run: u64,
) -> Result<()> {
    let unsupported = Error::UnsupportedOperation("TSQ 8000 Evo requires one positive EI centroid full scan method; timed SRM and mixed methods are unsupported");
    let range =
        crate::instrument_method::method_text(window).and_then(|text| full_scan_range(&text));
    let Some((low, high)) = range else {
        return Err(unsupported);
    };
    if scans.is_empty()
        || scans.iter().any(|s| {
            s.scan_event != 0
                || s.scan_segment != 0
                || s.low_mz.round() != low
                || s.high_mz.round() != high
        })
    {
        return Err(unsupported);
    }
    if scans
        .last()
        .and_then(|s| data.checked_add(s.offset)?.checked_add(FOOTER))
        != Some(run)
    {
        return Err(Error::UnrecognizedScanRecord { offset: run });
    }
    Ok(())
}

pub(crate) fn read_peaks<R: Read + Seek>(
    source: &mut R,
    data: u64,
    previous: Option<u64>,
    offset: u64,
) -> Result<Vec<Peak>> {
    let invalid = || Error::UnrecognizedScanRecord { offset };
    let start = match previous {
        Some(prev) => prev.checked_add(FOOTER).ok_or_else(invalid)?,
        None => 0,
    };
    // First n pairs (f32 mass, f32 abundance), then n uninterpreted bytes.
    // The penultimate footer word independently gives the pair byte count.
    let size = offset.checked_sub(start).ok_or_else(invalid)?;
    let count = size / 9;
    // A corrupt cumulative offset must not turn a single scan into a
    // file-sized allocation. The tested records contain hundreds of pairs.
    if !size.is_multiple_of(9) || count > 1_000_000 {
        return Err(invalid());
    }
    let footer = data.checked_add(offset).ok_or_else(invalid)?;
    let mut r = BinaryReader::new(source);
    if footer.checked_add(FOOTER).ok_or_else(invalid)? > r.length()? {
        return Err(invalid());
    }
    r.seek_to(footer + 48)?;
    if u64::from(r.read_u32()?) != count * 8 {
        return Err(invalid());
    }
    r.seek_to(data + start)?;
    let bytes = r.read_bytes((count * 8) as usize)?;
    let mut peaks = Vec::with_capacity(count as usize);
    for pair in bytes.as_chunks::<8>().0 {
        let mz = f64::from(f32::from_bits(crate::bytes::read_u32_le(pair, 0)?));
        let abundance = f32::from_bits(crate::bytes::read_u32_le(pair, 4)?);
        if !mz.is_finite() || mz <= 0.0 || !abundance.is_finite() || abundance < 0.0 {
            return Err(invalid());
        }
        peaks.push(Peak { mz, abundance });
    }
    Ok(peaks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn one_field_must_be_unique_and_exact() {
        let mut tag: Vec<u8> = [1u32, 3, 0, 25]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        tag.extend(
            "Scan Has Saturated Peaks:"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert_eq!(saturation_header(&tag).unwrap().fixed_record_size(), 1);
        assert!(saturation_header(&tag[..65]).is_none());
        assert!(saturation_header(&tag.repeat(2)).is_none());
        for pos in [0, 4, 8, 12, 16] {
            let mut other = tag.clone();
            other[pos] += 1;
            assert!(saturation_header(&other).is_none());
        }
    }

    #[test]
    fn only_a_single_unambiguous_full_scan_method() {
        let text = "Scan #1\rIonization mode: EI\nIon polarity: Positive\nData type: Centroid\nStart mass: 40 amu\nEnd mass: 450 amu\nScan time: 0.3 sec\nUse Collision Gas: No\nIs Q1 RF only: True\nIs Q3 RF only: False";
        assert_eq!(full_scan_range(text), Some((40.0, 450.0)));
        for conflict in [
            "Scan #2",
            "Timed Scan Type: SRM",
            "SRM/SIM Time: 0.1 sec",
            "Ion polarity: Negative",
            "Start mass: 50 amu",
        ] {
            assert!(full_scan_range(&format!("{text}\n{conflict}")).is_none());
        }
        let q1_scan = text
            .replace("Q1 RF only: True", "Q1 RF only: False")
            .replace("Q3 RF only: False", "Q3 RF only: True");
        assert_eq!(full_scan_range(&q1_scan), Some((40.0, 450.0)));
        for (from, to) in [
            ("Gas: No", "Gas: Yes"),
            ("Q1 RF only: True", "Q1 RF only: False"),
            ("Q3 RF only: False", "Q3 RF only: True"),
            ("Q1 RF only: True", "Q1 RF only: Unknown"),
        ] {
            assert!(full_scan_range(&text.replace(from, to)).is_none());
        }
        for missing in text.lines() {
            assert!(full_scan_range(&text.replace(missing, "")).is_none());
        }
    }

    fn record(mz: f32, intensity: f32) -> Vec<u8> {
        let mut bytes = mz.to_le_bytes().to_vec();
        bytes.extend(intensity.to_le_bytes());
        bytes.push(0x5a);
        bytes.extend([0; 56]);
        bytes[57] = 8;
        bytes
    }

    #[test]
    fn cumulative_offsets_and_footer_sizes() {
        let mut data = vec![0; 4];
        data.extend(record(50.125, 3.5));
        data.extend(record(79.0, 0.0));
        let mut source = Cursor::new(data);
        let first = read_peaks(&mut source, 4, None, 9).unwrap();
        assert_eq!((first[0].mz, first[0].abundance), (50.125, 3.5));
        let next = read_peaks(&mut source, 4, Some(9), 74).unwrap();
        assert_eq!((next[0].mz, next[0].abundance), (79.0, 0.0));
        for (start, end) in [
            (None, 10),
            (Some(9), 9),
            (Some(u64::MAX), 74),
            (None, u64::MAX),
        ] {
            assert!(read_peaks(&mut source, 4, start, end).is_err());
        }
        assert!(read_peaks(&mut source, u64::MAX, None, 9).is_err());
        source.get_mut().pop();
        assert!(read_peaks(&mut source, 4, Some(9), 74).is_err());
        source.get_mut()[61] = 7;
        assert!(read_peaks(&mut source, 4, None, 9).is_err());
    }

    #[test]
    fn invalid_values_do_not_reach_a_spectrum() {
        for (mz, v) in [
            (f32::NAN, 1.0),
            (0.0, 1.0),
            (3.0, -0.5),
            (3.0, f32::INFINITY),
        ] {
            assert!(read_peaks(&mut Cursor::new(record(mz, v)), 0, None, 9).is_err());
        }
    }
}
