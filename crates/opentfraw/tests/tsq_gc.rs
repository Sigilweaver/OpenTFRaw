//! Optional TSQ 8000 Evo pairs. See CORPUS.md for the public archive.
use opentfraw::{
    extract_spectrum, scan_metadata, Error, Polarity, RawFileReader, ScanDataFormat, ScanMode,
};
use std::io::Cursor;
use std::path::PathBuf;

#[test]
fn zenodo_6559101_full_scans_and_timed_srm() {
    let Some(dir) = std::env::var_os("OPENTFRAW_TSQ_GC").map(PathBuf::from) else {
        eprintln!("skipping: set OPENTFRAW_TSQ_GC to the Zenodo directory");
        return;
    };
    let mut scans = 0;
    let mut pairs = 0;
    for name in [
        "211210 A2",
        "211210 A5",
        "211210 WT",
        "211215 A1_nov",
        "211215 WT_nov",
    ] {
        let timed = std::fs::read(dir.join(format!("{name}.raw"))).unwrap();
        assert!(
            matches!(RawFileReader::open(Cursor::new(timed)), Err(Error::UnsupportedOperation(s)) if s.contains("timed SRM"))
        );
        let suffix = if name.ends_with("_nov") { " FS" } else { "_FS" };
        let bytes = std::fs::read(dir.join(format!("{name}{suffix}.raw"))).unwrap();
        let mut source = Cursor::new(bytes);
        let r = RawFileReader::open(&mut source).unwrap();
        assert_eq!(r.scan_format, ScanDataFormat::GcV66);
        assert!(!r.flat_peaks);
        assert!(r.srm_q1_by_event.is_empty());
        assert!(r.read_scan_srm_v66(&mut source, 1).is_err());
        assert!(r.read_scan_flat(&mut source, 1).is_err());
        assert!(r.read_scan(&mut source, 1).is_err());
        assert_eq!(r.scan_parameters.len(), r.scan_index.len());
        assert!(r
            .instrument_method_text(&mut source)
            .unwrap()
            .unwrap()
            .contains("Scan #1"));
        for i in 0..r.num_scans {
            let m = scan_metadata(&r, i).unwrap();
            let saturated = matches!(name, "211210 A5" | "211210 WT") && matches!(i, 1934 | 1935);
            assert_eq!(
                r.scan_params(m.scan_number).unwrap().has_saturated_peaks(),
                Some(saturated)
            );
            assert!(m.is_ms1 && m.ms_level == 1 && m.precursor.is_none());
            assert_eq!(m.polarity, Some(Polarity::Positive));
            assert_eq!(m.scan_mode, Some(ScanMode::Centroid));
            assert_eq!(m.scan_windows, [(m.low_mz, m.high_mz)]);
            assert!(m.filter.unwrap().starts_with("+ c EI Full ms ["));
            let s = extract_spectrum(&r, &mut source, i, i % 2 == 0).unwrap();
            assert_eq!(s.mz.len(), s.intensity.len());
            assert!(s.mz.windows(2).all(|p| p[0] <= p[1]));
            assert!(s
                .mz
                .iter()
                .zip(&s.intensity)
                .any(|(&mz, &v)| mz == m.base_peak_mz && f64::from(v) == m.base_peak_intensity));
            assert_eq!(
                s.intensity.iter().map(|&v| f64::from(v)).sum::<f64>(),
                m.total_ion_current
            );
            assert_eq!(
                f64::from(s.intensity.iter().copied().fold(0.0, f32::max)),
                m.base_peak_intensity
            );
            let peaks = r.read_scan_peaks(&mut source, m.scan_number).unwrap();
            assert!(peaks.iter().map(|p| p.mz).eq(s.mz.iter().copied()));
            scans += 1;
            pairs += peaks.len();
        }
    }
    assert_eq!((scans, pairs), (12555, 4288086));
}

#[test]
fn zenodo_6559101_rejects_bad_windows_events_and_parameter_records() {
    let Some(dir) = std::env::var_os("OPENTFRAW_TSQ_GC").map(PathBuf::from) else {
        eprintln!("skipping: set OPENTFRAW_TSQ_GC to the Zenodo directory");
        return;
    };
    let bytes = std::fs::read(dir.join("211210 A2_FS.raw")).unwrap();
    let r = RawFileReader::open(Cursor::new(&bytes)).unwrap();
    let index = r.run_header.scan_index_addr as usize;
    let params = r.run_header.scan_params_addr as usize;
    for (offset, value) in [
        (index + 8, 1),
        (index + 10, 1),
        (index + 63, 0),
        (params, 2),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(RawFileReader::open(Cursor::new(bad)).is_err());
    }
    assert!(RawFileReader::open(Cursor::new(&bytes[..params + 1])).is_err());
}

#[test]
fn zenodo_6559101_requires_verified_scan_parameters() {
    let Some(dir) = std::env::var_os("OPENTFRAW_TSQ_GC").map(PathBuf::from) else {
        eprintln!("skipping: set OPENTFRAW_TSQ_GC to the Zenodo directory");
        return;
    };
    let mut bytes = std::fs::read(dir.join("211210 A2_FS.raw")).unwrap();
    let raw = RawFileReader::open(Cursor::new(&bytes)).unwrap();
    let run = &raw.run_header;
    assert_eq!(run.sample_info.error_log_length, 0);
    let start = run.error_log_addr as usize;
    let end = run.scan_index_addr as usize;
    let label: Vec<_> = "Scan Has Saturated Peaks:"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let label_start = start
        + bytes[start..end]
            .windows(label.len())
            .position(|window| window == label)
            .unwrap();

    // Clear the unrelated multi-field schema. Otherwise the generic search
    // fails on its record size and hides the missing GC validation.
    bytes[label_start + label.len()..end].fill(0);
    RawFileReader::open(Cursor::new(&bytes)).unwrap();
    let mut missing = bytes.clone();
    missing[start..end].fill(0);
    assert!(matches!(
        RawFileReader::open(Cursor::new(missing)),
        Err(Error::UnsupportedOperation("unverified GC acquisition"))
    ));

    // v66 RunHeader: SampleInfo, 13 filenames, two f64s, two defunct
    // addresses, then ntrailer and nparams. Keep the valid descriptor.
    let count =
        run.own_addr as usize + opentfraw::sample_info::SampleInfo::SIZE + 13 * 520 + 2 * 8 + 3 * 4;
    assert_eq!(bytes[count..count + 4], raw.num_scans.to_le_bytes());
    bytes[count..count + 4].fill(0);
    assert!(matches!(
        RawFileReader::open(Cursor::new(bytes)),
        Err(Error::UnsupportedOperation("unverified GC acquisition"))
    ));
}
