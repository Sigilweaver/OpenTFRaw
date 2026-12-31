# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [4.1.0] - 2026-12-31

### Added

- Expose the recorded scan saturation flag as `ScanParams::has_saturated_peaks`
  and `opentfraw.has_saturated_peaks` in scan extras and mzML, for any
  instrument that records it. Omit the field when the Boolean is unavailable.
- Read TSQ 8000 Evo v66 positive EI centroid full scans, including the
  single-Boolean scan-parameter schema. Timed SRM and unverified methods
  on this instrument return an explicit unsupported acquisition error when
  the file is opened. Files from both kinds of method failed to open before,
  with a read error. Full scans require a verified schema, one Boolean per
  scan and a method that names a Q1 or Q3 full scan.

### Fixed

- On a scan exported as its profile curve, the total and base peak from the
  scan index are marked as the instrument's own measurement
  (`summary_basis`), because they do not describe the exported points. The
  values are unchanged. The conformance harness and `vendor2mzml validate` no
  longer fail profile files for that difference (#102).
- Read complete UTF-16LE Text streams from embedded compound methods before
  falling back to a contiguous text fragment. This recovers the scan settings
  in TSQ 8000 Evo methods split across sectors.

## [4.0.0] - 2026-11-27

### Changed

- **Breaking (Python):** the minimum Python version is 3.10 (was 3.8), and
  wheels are built for `abi3-py310`. This follows the project's supported
  Python versions.
- **Breaking (Rust):** adopts `openmassspec-core` 4.0.0. `OpenTfRawSource`
  implements `SpectrumSource` only for `R: Read + Seek + Send`, and so do
  `mzml::write_mzml` and `mzml::write_indexed_mzml`, because Core's spectrum
  iterator is `Send`.
- **Breaking (Python):** `iter_records()` and `run_info()` return Core 4
  records. The precursor's `collision_energy` and `ce_is_nce` are replaced by
  `collision_energies`, a list of `{"value", "unit"}` (`"nce"` or `"ev"`;
  `unit` is `None` when the file does not say). `analyzer` labels are Core's:
  `"tof"` where 3.x gave `"tofms"`. The unit of a collision energy is no
  longer assumed to be eV: see Fixed. Core 4's writer refuses records it used
  to write; see the README, Known issues and gaps, and `MIGRATING-4.0.md`.
- `to_mzml` (Python `allow=[...]`, example `--allow <check>`) relaxes the
  writer's strict checks `unknown_collision_energy_unit`,
  `dangling_precursor_ref`, `spectrum_count_shortfall` and `unknown_scan_mode`
  (which never applies: every exported scan has a scan mode). A relaxed record is written with a warning
  userParam, and a `UserWarning` (Python) or a message (example) counts each
  warning code the write produced.
- `PrecursorInfo` gains `collision_energy_unit`, `collision_energy_source` and
  `collision_energy_steps`; `ce_is_nce` stays and is true only when the unit
  is NCE. Python `scan()` gains `collision_energy_unit`,
  `collision_energy_source` and `collision_energy_steps`. Each spectrum gains
  the `opentfraw.collision_energy_source` extra field. `RawFileReader` gains
  `scan_event_energy_unit`.
- Activation code 4 on an FTMS analyzer is passed to Core as `HCD`, which is
  written as beam-type collision-induced dissociation (MS:1000422), the term
  3.x wrote. Core 4 writes `CID` as MS:1000133 and no longer chooses from the
  analyzer. The mzML output is unchanged; `iter_records()` reports `"hcd"`
  where 3.x reported `"cid"`.
- **Breaking (Rust):** the TSQ Vantage peak-count flags added in 3.1.1 use
  Core's warnings. A recovered or unverified scan carries the warning
  `opentfraw.peak_count_recovered` or `opentfraw.peak_count_unverified` (a
  userParam named `openmassspec: warning <code>` in mzML, counted in the write
  summary) instead of the spectrum `extra` key of that name.
  `OpenTfRawSource::recovered_peak_count_scans()` and
  `unverified_peak_count_scans()` keep their meaning and are counted from those
  warnings. `RECOVERED_PEAK_COUNT_KEY` / `UNVERIFIED_PEAK_COUNT_KEY` are
  deprecated aliases of `RECOVERED_PEAK_COUNT_CODE` /
  `UNVERIFIED_PEAK_COUNT_CODE` (the same strings, now warning codes, not `extra`
  keys). With the recovery, PXD020246 converts by
  default (35,098 spectra, 1,969 with the recovered warning); Core's writer
  refuses only an unverified scan whose m/z is not finite and ascending.

### Fixed

- The unit of a scan-event collision energy was always reported as eV. On the
  LTQ, Velos, Elite and FT files the embedded method says
  `Normalized Coll. Energy: 35.0`, so those energies are NCE: mzML now writes
  `normalized collision energy` (MS:1000138) instead of `collision energy`
  (MS:1000045) for them. The statement is searched in every text block of the
  method region, so it is found on Fusion Lumos and LTQ Orbitrap files, where
  the longest text block is a device description. When the method states no
  unit, the energy has none (see Known issues and gaps).
- A stepped collision energy (a trailer label such as `"29.10,30.00,30.90"`)
  gave one value from the scan event, in eV. It now carries every step with
  the label's unit, and the single `collision_energy` is their mean. On
  PXD064117 this also gives 1,343 EThcD scans a supplemental collision energy
  they did not have in 3.1.0.
- mzML written without `include_profile` labelled the centroid peak list of a
  profile-mode scan as a profile spectrum (MS:1000128). It is now centroid.
  This also gives such scans a scan mode where the scan event's mode is
  unreadable.
- mzML wrote the acquisition range of a scan (for example 300 to 2000) as its
  lowest and highest observed m/z. Those terms now hold the first and last m/z
  of the written peaks, and the acquisition range is written as the scan
  window (`scanWindowList`), as Core 4 defines it. An SRM scan's windows are
  its product-ion windows, to four decimals. `ScanMetadata` gains
  `scan_windows`.
- A scan with no peaks (8,822 of 11.9 million scans in the 291-file corpus,
  mostly ion-trap MS2) was written with base peak m/z and intensity 0, the
  scan index's values for it. It now has no base peak, and carries the Core
  warning `empty_spectrum` (Core's `WarningKind::EmptySpectrum`; a userParam
  in mzML, counted in the write summary).
- A scan whose trailer states a charge but whose precursor has no m/z (50
  scans in 5 corpus files, all with misread scan events) made Core's writer
  refuse the file. The precursor now has no `charge`; the charge is kept in
  the spectrum's `extra` as `opentfraw.precursor_charge`, with the warning
  `opentfraw.charge_without_selected_mz` (public constants
  `mzml::UNPLACED_CHARGE_KEY` and `mzml::CHARGE_WITHOUT_SELECTED_MZ_CODE`), so
  the file converts and no decoded value is lost.

## [3.1.1] - 2026-11-27

### Added

- API for TSQ Vantage peak counts: `PeakCountCheck` (`Agreed`, `Recovered`,
  `Unverified`), `SpectrumRecord.peak_count`,
  `RawFileReader::read_scan_flat_checked`, `read_peaks_only_checked`,
  `peak_counts_recovered()`, `peak_counts_unverified()`,
  `OpenTfRawSource::recovered_peak_count_scans()` and
  `unverified_peak_count_scans()`, and the constants
  `mzml::RECOVERED_PEAK_COUNT_KEY` and `mzml::UNVERIFIED_PEAK_COUNT_KEY`. See
  Fixed.
- `RawFileReader::v63_transition_events_skipped`: the number of scan events of
  a TSQ Vantage file for which open found no transition (the event's first
  scan had no readable peaks, or matched no transition record). Their
  precursor m/z, product windows and collision energy are absent.
- `scan_filter()` renders `lock` between the scan type and `ms<n>` on a scan
  whose trailer reports a found lock mass (`Number of LM Found:` above zero),
  for example `FTMS + p NSI Full lock ms [350.0000-1500.0000]`. (#58)
  The configured count (`Number of Lock Masses:`) alone does not render it.
  A scan with zero matches renders no `lock`, including the scans in the
  public Q Exactive HF-X and Exploris 480 acquisitions that keep the
  previous scan's nonzero correction. Whether such a scan should render
  `lock` is undecided and is listed under Known issues and gaps in the
  README. The distinct matched and configured count accessors and extra
  fields, and the compatibility aliases, are unchanged from 3.0.0.

- FlatV66 TSQ SRM transition parameters are decoded from the pre-scan method
  stream. (#81, @fdingler)
  Scans report `collision_energy`, `isolation_width`, the RF lens voltage
  (`opentfraw.s_lens_rf_level`) and the dwell time
  (`opentfraw.dwell_time_ms`). `opentfraw.srm_collision_energies` lists the
  collision energies when transitions that share a precursor m/z differ.
  `RawFileReader::instrument_method_text` reads up to 4 MB so large embedded
  method files are found, and the minimum Q1 and Q3 limits are lowered to 10.0
  and 5.0 to admit small-molecule transitions.

### Fixed

- TSQ Vantage (format version 63) scans with a peak count the default guess
  missed were decoded misaligned. A flat-peak record does not state its peak
  count; the reader assumed `data_size - 1` and tried `data_size - 2` only when
  the first m/z looked implausible, so a scan with fewer peaks gave m/z values
  such as 0.0, then -3.5e14 and 1e-31. In PXD020246, 1,969 of 35,098 scans were
  affected (1,911 with unsorted or non-finite m/z, 4 that failed to decode, 54
  with ascending but wrong values). The reader now checks the default read
  against the scan index (finite, ascending m/z; intensity sum equal to the
  total current within 1e-6; m/z inside the indexed range). When it disagrees,
  every count from `data_size - 1` to `data_size - 12` is tried:
  - exactly one agrees: that count is used and the scan is *recovered*;
  - none or more than one agrees (a tie is never broken, and a count of zero
    is never tried): the default read is returned unchanged and the scan is
    *unverified*.
  Both are flagged on every read path. `PeakCountCheck` (`Agreed`, `Recovered`,
  `Unverified`) is returned by `RawFileReader::read_scan_flat_checked` and
  `read_peaks_only_checked` and is the new `peak_count` field of
  `SpectrumRecord` (`extract_spectrum`, `iter_spectra`). The spectrum `extra`
  fields `opentfraw.peak_count_recovered` and `opentfraw.peak_count_unverified`
  (userParams in mzML, written whatever `ExtraFields` selects) mark them.
  `OpenTfRawSource::recovered_peak_count_scans()` and
  `unverified_peak_count_scans()`, `RawFileReader::peak_counts_recovered()` and
  `peak_counts_unverified()` count them; Python `peaks()`, `scan()` and
  `to_mzml` emit a `UserWarning`, and the `to_mzml` example prints a warning.
  `read_scan_flat`, `read_scan_peaks` and `read_peaks_only` return the
  recovered peaks and only count. The 33,129 scans of PXD020246 that agree with
  the index decode identically; no scan of it is unverified.
- `CITATION.cff` identifies the Zenodo concept DOI (10.5281/zenodo.20470600),
  which resolves to the latest archived version, instead of the DOI of the
  1.1.0 version record.

## [3.1.0] - 2026-10-20

### Added

- Per-centroid descriptor words in Rust `ScanDataPacket.descriptors` and
  Python `centroid_labels()["descriptor"]`. (#79)
  FT scans store one u32 per centroid after the peak list, which the reader
  skipped. The Python array is uint32, aligned with `mz`, and zero-filled for
  scans without the stream. The word is passed through as stored: bits 0-19
  are the peak's position in the peak list, bit 21 marks a matched lock-mass
  centroid in the tested public acquisitions, and bits 24 and up hold a number
  that reads as an assigned charge state. What bits 20, 22 and 23 mark is not
  established. Details are in the format docs, section 16.2.
- Python `profile_chunks()`: how a scan's profile is stored, or `None` when
  it stores none. (#88)
  It returns the profile header's `first_value`, `step` and `nbins`, each
  chunk's `first_bin`, `n_points` and `fudge` (the m/z correction stored with
  the chunk, `NaN` where the packet layout stores none) and the scan event's
  `coefficients`. `profile()` folds the fudge into its m/z values; this keeps
  it apart from the frequency-to-m/z conversion.
- `Error::InvalidPrecursorMz` for a scan-event reaction whose precursor m/z is
  negative or non-finite. (#87)

### Fixed

- Multiplexed Q Exactive and Exploris scan events are read at their own record
  boundaries, with every precursor. (#87)
  Their v66 bodies start with a reaction count and hold one 56-byte reaction
  per precursor, so a scan with two precursors has a record 56 bytes longer
  than one with a single precursor. The reader inferred one record size from
  the stream length and read every record after the first at a drifting
  offset. The records are now walked by the reaction count, and the walk is
  used only when it ends exactly at the end of the stream. On the public
  PXD021080 Q Exactive HF and HF-X PRM files, MS2 scans, most of which read as
  MS1 before, now report the right MS order, scan filter and every precursor.
  A reaction with a negative or non-finite precursor m/z is now a decode error
  instead of being dropped.
- Scan events of v66 files whose events carry a name are read at their own
  record boundaries. (#86)
  Orbitrap Exploris targeted-MS2 events store the name of their
  inclusion-list entry after the 136-byte body, as a UTF-16 character count
  and the characters, so their records are longer than the others and were
  read at a drifting offset like the multiplexed ones. The records are now
  walked by that count, under the same exact-end condition. Files without
  named events read as before. No public corpus file has named events; the
  layout is covered by unit tests only.
- Read the method XML as a compound-file stream. (#77, fixes #57)
  Source CID energy no longer depends on how the embedded method file is laid
  out. The XML is now read as the `Data` stream of the method's compound file,
  by its sector chain and recorded length. The text scan used before ended
  early where the stream's sectors were not adjacent, and ran on into bytes
  left after the stream's end. Either way the XML did not parse, and
  `sid=<energy>` and the source CID extra fields were left out.
  `instrument_method_text()` is unchanged.
- Disambiguate FlatV66 SRM transitions sharing a product m/z by scan event,
  fixing incorrect `precursor_mz` and filter strings in TSQ SRM files. (#80)
- Match full-width FlatV66 event IDs and enforce the shared-product corpus
  regression. (#82)

### Documentation

- Qualify the centroid lock-mass flag guarantee: bit 21 is evidenced by
  tested public acquisitions, not guaranteed for every instrument or
  firmware. (#84)
- Generate and validate docs indexes with shared tooling. (#83)
- Point the Mascope entry under "Used by" at Ultra Trace. (#89)

### Maintenance

- Allow manual Audit runs. (#76)

## [3.0.0] - 2026-10-11

### Breaking

Every public API change since 2.0.0. See `MIGRATING-3.0.md` for how to
update code. Later 3.x releases add variants, fields and accessors as
minor versions.

- Requires `openmassspec-core` 3.0.
- Unreadable scans are errors, not skipped:
  - `OpenTfRawSource::iter_spectra` yields one `openmassspec_core::Result`
    per scan; `iter_chromatograms` yields `Result` items.
  - `extract_spectrum` returns `Result<SpectrumRecord>` (was `Option`); an
    out-of-range index is the new `Error::ScanIndexOutOfRange`.
  - `iter_spectra` yields `Result<SpectrumRecord>` and one item per scan.
  - `write_mzml` and `write_indexed_mzml` return
    `Result<openmassspec_core::WriteSummary>` (was `Result<()>`) and stop at
    the first unreadable scan.
  - `RawFileReader::instrument_method_text` returns
    `Result<Option<String>>` (was `Option<String>`), and `RawFileReader::open`
    fails when the embedded method region cannot be read.
- `Error` is `#[non_exhaustive]` and gains `Core` (an
  `openmassspec_core::Error`), `ScanIndexOutOfRange`, and
  `UnrecognizedScanRecord` (a TSQ flat-peak record that matches no known
  layout; this was `UnexpectedEof` with `needed: 0`).
  `From<opentfraw::Error> for openmassspec_core::Error` is added.
- `#[non_exhaustive]` on every public enum: `Analyzer`, `Polarity`,
  `ScanMode`, `MsPower`, `ScanType`, `Ionization`, `Activation`,
  `GenericType`, `GenericValue`, `DeviceFamily`, `ScanDataFormat`,
  `ControllerType`, `ExtraFields`, `Error`. Matches outside the crate need a
  wildcard arm.
- `#[non_exhaustive]` on every public struct with public fields:
  `RawFileReader`, `ControllerInfo`, `StatusLogRecord`, `ScanEvent`,
  `ScanEventPreamble`, `Reaction`, `FractionCollector`, `ScanIndexEntry`,
  `ScanDataPacket`, `PacketHeader`, `Peak`, `NoiseNode`, `Profile`,
  `ProfileChunk`, `GenericDataDescriptor`, `GenericDataHeader`,
  `GenericRecord`, `FileHeader`, `AuditTag`, `SampleInfo`, `RunHeader`,
  `RawFileInfo`, `RawFileInfoPreamble`, `SeqRow`, `InjectionData`,
  `ErrorEntry`, `PrecursorInfo`, `SpectrumRecord`. Fields stay public for
  reading; struct literals no longer compile outside the crate.
- The scan-event types expose accessor methods instead of public fields,
  so the scan-event decoder can change how it stores them in a minor
  release: `ScanEvent::preamble()`, `reactions()`, `fraction_collectors()`,
  `coefficients()`; `Reaction::precursor_mz()`, `energy()`;
  `FractionCollector::low_mz()`, `high_mz()`; `ScanEventPreamble::bytes()`.
- `ScanParams` and `StatusLogEntry` no longer expose their tuple field; use
  the new `ScanParams::new` / `StatusLogEntry::new` and the existing
  `record()`.
- Removed fields that held undecoded bytes: `AuditTag::unknown_long`,
  `RunHeader::unk_addr`, `Reaction::unknown_double`,
  `Reaction::unknown_long1`, `Reaction::unknown_long2`.
- Removed from the public API (now crate-private): `scan_data::read_flat_peaks`,
  `scan_data::read_scan_srm_v66`, `scan_data::read_scan_srm_v66_windows`,
  `scan_data::search_v63_transition`, `scan_filter::build_filter`,
  `DeviceFamily::detect_instrument`, `DeviceFamily::detect_from_model_strings`,
  `DeviceFamily::detect_heuristic`, `DetectedInstrument`. The reader methods
  `read_scan_flat`, `read_scan_srm_v66` and `scan_filter`, and the fields
  `device_family` and `instrument_model`, cover the same data.
- Removed the deprecated `DeviceFamily::detect`.
- Also breaking, described under Changed and Removed below: the `Activation`
  variants, `scan_filter::build_filter`'s `supplemental_energy` argument,
  the removed trailer label fallbacks, `ScanParams::supplemental_activation_energy`,
  the removed `StatusLogEntry` accessors and `opentfraw.status.*` extras,
  `ControllerType`'s variants, and the `RawFileReader::inst_log` type.
- Python: `RawFile.iter_records()` and `RawFile.read_chromatograms()` raise
  `OSError` when a scan or chromatogram cannot be decoded,
  `RawFile.instrument_method_text()` raises `OSError` when the file cannot be
  read, and `RawFile.to_mzml()` raises at the first unreadable scan instead
  of leaving it out. For example, `PXD020246_TSQVantage.RAW` has 4 of
  35,098 scans whose flat-peak record matches no known layout; it used to
  convert without them and now fails. Pass `skip_unreadable=True` (see
  Added), or use the `to_mzml` example's new `--skip-unreadable` flag, to
  write the other scans.

### Added

- `ScanParams::new`, `StatusLogEntry::new`, `GenericRecord::new`,
  `ScanMode::as_str`.
- Separate matched and configured lock-mass counts in Rust accessors, Python
  extras, canonical spectrum records, and mzML userParams, including status-log
  variants. Missing matched counts stay absent rather than becoming the
  configured count. The existing combined accessor and extra key retain their
  compatibility fallback; `scan_filter()` still leaves the unproven `lock`
  token unset. (#58)
- `RawFileReader::source_cid_by_method_event`: declared source CID energy
  from the embedded method XML, keyed by (segment, event).
- ETD and EThcD activation. In version 66 files, scan-event preamble
  byte 120 is 1 on electron-transfer MSn scans; such a scan whose byte 24
  is 1 or 4 decodes as `Activation::ETD`. An ETD MS2 scan read out in the
  Orbitrap with a second, precursor-less reaction decodes as
  `Activation::EThcD`. New `ScanEvent::activation()` returns this;
  `ScanEventPreamble::activation()` returns ETD but cannot tell EThcD.
  Evidence: the three Orbitrap Velos Pro ETD files of PRIDE PXD006767
  (method "Activation Type: ETD", byte 120 = 1 on all 10,836 MS2 scans,
  0 on all MS1 scans) and five EThcD files of PXD077396 and PXD070648
  (method "Is EThcD Active = True", byte 120 = 1 on all 59,034 MS2 scans).
  CID and HCD files have 0 or 2 there. Details are in the format docs,
  section 22.5. Python `activation` reports `"etd"` or `"ethcd"`.
- Python: `RawFile.to_mzml(..., skip_unreadable=False)`. With
  `skip_unreadable=True`, scans that cannot be decoded are left out instead
  of raising, a `UserWarning` gives the count, and the call returns it.
  `to_mzml` now returns the number of records left out (always 0 by
  default) instead of `None`.

### Changed

- `centroid_labels()` `noise` and `baseline`, and the Rust `NoiseNode`,
  `ScanDataPacket.noise_nodes` and `noise_at()`, are now documented as raw
  stored values from the scan's triplet stream. Their reading as noise and
  baseline is unconfirmed; the names are unchanged. `centroid_labels()`
  `signal_to_noise` is now documented as computed by this library with a
  formula matched against vendor software output, not taken from a public
  source.

- mzML and canonical run metadata no longer include the acquisition
  computer name or the original directory, and original file and method
  paths are reduced to file names. Call
  `OpenTfRawSource::with_acquisition_paths(true)` to restore the full
  values; `RawFileReader` still exposes them directly.
- mzML `<software>` now reports the real opentfraw version instead of a
  fixed `0.1.0`.
- MSRV is now Rust 1.88, matching `openmassspec-core` 3.0.
- mzML: a precursor whose activation method is not decoded, which includes
  every SRM scan from TSQ files, no longer gets a
  `collision-induced dissociation` (MS:1000133) term in `<activation>`
  (openmassspec-core 3.0 writer). The PSI-MS CV version written in `<cv>` is
  the one core 3.0 ships.
- **Breaking (Rust):** `Activation` names only methods with corpus
  evidence. Byte 24 of the scan event gives `HCD` (1) and `CID` (4); every
  other non-zero code decodes as the new `Activation::Unknown(u8)`, which
  holds the raw byte. `ETD` and `EThcD` no longer come from byte 24 codes:
  they are decoded from preamble byte 120 (see Added). The `MPID`, `ECD`,
  `IRMPD`, `PD`, `PQD`, `UVPD` and `SID` variants are removed: no public
  source documents their codes, and every corpus scan that carries one has
  an implausible scan event (for example EI ionization on a nanospray
  Orbitrap run). For an unknown code the scan filter omits the
  `@<method>` clause, the mzML `<activation>` carries no
  dissociation-method term, and Python `activation` is `"unknown"`.
- **Breaking (Rust):** `scan_filter::build_filter` no longer takes a
  `supplemental_energy` argument; it only fed the removed code-12 EThcD
  clause.
- **Breaking:** typed trailer accessors read only labels
  that occur in the reference corpus. These label fallbacks are removed,
  and none of them occurs in any of the 291 corpus files, so no decoded
  value changes:
  - `monoisotopic_mz`: `MS2 Isolation M/Z:`, `Isolation Center M/Z:`,
    `Precursor M/Z:`
  - `activation_energy` and `activation_energy_is_nce`: `CE:`,
    `Normalized Collision Energy:`, `HCD Energy (eV):`,
    `Collision Energy (eV):`. Energy now comes from `HCD Energy:` or
    `HCD Energy V:` (NCE), else `HCD Energy eV:` (eV).
  - `isolation_width_mz`: `MSn Isolation Width:`, `Isolation Width (M/Z):`,
    `MS2 Isolation Width (M/Z):`; `isolation_target_mz`: `Target M/Z:`
  - `ion_injection_time_ms`: `Ion Inject Time (ms):`
  - `possible_charge_states`: `Possible Charge States:`. It now returns the
    selected charge (`Charge State:`) as a one-element list.
- **Breaking:** `ScanParams::supplemental_activation_energy`,
  `StatusLogEntry::spray_voltage`, `StatusLogEntry::capillary_temperature`
  and the extra fields `opentfraw.supplemental_activation_energy`,
  `opentfraw.status.spray_voltage` and
  `opentfraw.status.capillary_temperature` are removed. None of the labels
  they read occurs in any corpus file, so none of them ever returned a
  value there. Any such label in another file is still returned by
  `scan_parameters` / `status_log` under its own name.
- **Breaking (Rust):** `ControllerType` has only `Ms` and `Other`. The
  `Analog`, `Adc`, `Pda` and `Uv` variants were never produced: no byte that
  names a non-MS controller's kind is decoded.

### Removed

- **Breaking:** the 9 `opentfraw.status.*` extra fields and the
  `StatusLogEntry` accessors that fed them (`ion_injection_time_ms`,
  `ft_resolution`, `faims_cv`, `s_lens_rf_level`, `analyzer_temperature`,
  `lock_mass_correction_ppm` and the three lock-mass counts) are removed.
  Their labels do not occur in any status log, so they were always empty;
  the same values are emitted per scan from scan parameters. The decoded
  status log is still available through Rust `status_log_record` and
  Python `status_log()`.

### Fixed

- The instrument status log is decoded. It was never found: the reader
  looked for its header at `inst_log_addr`, which addresses the first
  record, and skipped v57-v63 files entirely. The header is now read after
  the InstID block that follows the RunHeader, each record's leading
  Float32 time is read, and the layout is checked against `inst_log_addr`
  and `error_log_addr`. All 291 corpus files (v63, v64, v66) now decode,
  828,554 records in total. A scan now gets the status-log record in effect
  at its start time instead of the record with the scan's index, since the
  log is written every few seconds rather than once per scan. Records on a
  different clock (a pre-acquisition block on some Tribrid files, a
  trailing zero-time record on a TSQ Quantum file) are kept but not matched
  to scans.
- A status log that cannot be decoded is reported instead of looking
  empty: `RawFileReader::status_log_error`, Python
  `RawFile.status_log_error`, and the mzML run-level
  `opentfraw.status_log_error` userParam give the reason, and Python
  `status_log()` raises `ValueError`.
- **Breaking (Rust):** `RawFileReader::inst_log` is now
  `Vec<StatusLogRecord>` (time in minutes plus the values), with the new
  fields `inst_log_time_axis` and `status_log_error` and the new method
  `status_log_record`.

- SRM scan filters (TSQ files) no longer contain an ionization token. It
  was a fixed `NSI` for v63 files and `ESI` for v66 files, but these files
  have no scan event to read the ionization from, and the embedded methods
  disagree with the fixed value (PXD056439 records an NSI source and
  PXD041995 an H-ESI source; both got `ESI`). Filters now read, for example,
  `+ c SRM ms2 356.690@cid15.44 [311.827-312.527, ...]`.

- mzML instrument CV terms: 13 models had a wrong accession or name,
  including Orbitrap Astral (was `MS:1003355`, "bottom-up proteomics") and
  Orbitrap Ascend (was the Exploris 480 term). Every detected model with a
  PSI-MS term now maps to it; others get the generic Thermo Fisher
  Scientific term plus an `opentfraw.instrument_model` userParam. A test
  checks the table against psi-ms.obo.
- Profile m/z for an unrecognised calibration layout is now NaN instead of
  the raw frequency. mzML drops such points and records how many in the
  spectrum's `opentfraw.unconverted_profile_bins` userParam; Python
  `profile()` returns NaN.
- An invalid UTF-16 character in a trailer or status-log string no longer
  fails the whole file open; the value decodes with replacement characters.
- ETD scans were labelled CID. On the three PXD006767 ETD files all 10,836
  MS2 spectra had a `collision-induced dissociation` term and a 130 eV
  `collision energy`; they now have `electron transfer dissociation`
  (MS:1000598) and no collision energy, since the stored 130 is the
  method's ETD activation time. Their scan filters read `@etd130.00`
  instead of `@cid130.00`. The 59,034 EThcD MS2 spectra of PXD077396 and
  PXD070648 had `beam-type collision-induced dissociation` and a
  `collision energy` in eV taken from the reaction record (95.83 at charge
  2 on PXD077396); they now have `electron transfer dissociation` plus
  `electron transfer higher-energy collision dissociation` (MS:1002631) and
  no collision energy, since that value scales with 1/z^2 of the charge
  state like a charge-dependent ETD reaction time. Their filters are
  unchanged (`@etd@hcd`). Across every scan of the 291 corpus files,
  the only other activation changes are 132 scans in 4 files with misread
  scan events (131 in PXD064117 and PXD067311, whose methods enable EThcD,
  and 1 in PXD039587), which now read ETD instead of CID.
- README and CORPUS.md coverage claims match the corpus: format versions
  63, 64 and 66 only (not 8 through 66), no LCQ-family file (the
  "LCQ Classic" files of PXD044152 are Orbitrap Exploris 480 by file
  header, and the "TSQ Quantiva" file is TSQ Altis), and no UVPD, ECD or
  correctly decoded MS3 data. The README gains a "Known issues and gaps"
  section.
- README and docs-site Rust examples buffer scan reads and compile against
  the current `read_scan_peaks` return type.
- Python docstrings for `peaks()` and `iter_scans()`; two broken rustdoc
  links.

- Orbitrap MS1 profiles in 96-byte event bodies now use the calibration
  coefficients after the acquisition window. This fixes frequency values
  returned as m/z on Fusion Lumos, Eclipse and Orbitrap Elite files; centroid
  spectra were unaffected.
- Fusion Lumos DIA scan events now validate the 232/288-byte layout before
  choosing a variable-length event family. This keeps isolation windows aligned
  across the complete PXD031322 event stream and preserves existing 232/344
  and uniform event layouts. (#44)
- Source CID energy now appears as `sid=<energy>` in scan filters when a
  positive per-scan trailer value or an explicitly linked method XML scan event
  supplies it. Source energy and its provenance also reach Python and mzML
  extra fields. Unknown source-on flags remain unset; method settings are
  never broadcast across unrelated scan events.

### Validation

- New corpus test checks, for every scan of the CI fixture, that the most
  intense decoded centroid matches the scan-index base peak and that every
  centroid lies inside the scan window. Also passes on all 152,328 scans of
  PXD031322 (Fusion Lumos).
- CI sets `REQUIRE_CORPUS=1`, so corpus tests fail instead of skipping when
  the fixture is missing, and Rust and pytest share one fixture name.
- Verify trailer-free source-CID recovery on all 6,674 scans of a public
  negative-polarity Q Exactive Plus acquisition (GlycoPOST GPST000122).
  The embedded method supplies 70 eV for its MS1 and MS2 events. The original
  single-SIM 20 eV report remains unverified. (#57)

## [2.0.0] - 2026-09-28

### Added

- Python can stream complete canonical spectrum records and read canonical
  run metadata and chromatograms. Run extras preserve decoded sample,
  injection, workstation, and method fields.

### Changed

- **Breaking (Rust):** adopts `openmassspec-core` 2.0.0 (arrow 60). Python
  users are unaffected.

### Fixed

- `instrument_model` is now detected for files written without an embedded
  instrument method. When the pre-scan-data window names no model, the
  model strings of the InstID block that follows the MS RunHeader are
  matched against the registry instead. Files that already detected a model
  are unchanged. Layout confirmed on v57, v64, and v66 files. (#59)

## [1.6.0] - 2026-09-24

### Added

- `scan_metadata()` and `ScanMetadata`: every per-scan field of a
  `SpectrumRecord` except the peak arrays, plus the scan index's
  `scan_event`, `scan_segment` and `data_size` and the scan's analyzer.
  `extract_spectrum()` and the mzML writer are now built on it; mzML output is
  unchanged.
- Python `scan()`/`iter_scans()` dictionaries now carry `analyzer`,
  `faims_cv`, `isolation_target_mz`, `collision_energy_is_nce`, `activation`
  and `master_scan_number`.
- `extra` module: every decoded per-scan value without a first-class
  `openmassspec_core` field (resolution, AGC, lock mass, elapsed scan time,
  SPS masses, conversion parameters, instrument-status values and more, 41
  keys in all) is registered under a stable `opentfraw.*` key.
  `OpenTfRawSource` fills `SpectrumRecord::extra` with them, selectable with
  `OpenTfRawSource::with_extra_fields(ExtraFields::...)`. Python `scan()` carries
  them as an `extra` dict, `to_mzml()` takes `extra_fields` /
  `exclude_extra_fields`, and `opentfraw.extra_field_keys()` lists the keys.
- Python `scan_table()`: the metadata of every scan as columns (one list
  per `scan()` key, peak arrays excluded), ready for
  `pandas.DataFrame(raw.scan_table())`. It reads no peak data, so it runs
  about 9x faster than `iter_scans()` on the test fixture.
- The `openmassspec_core` adapter now fills `SpectrumRecord::analyzer`,
  `SpectrumRecord::acquisition_event_id` (from the scan index's scan event;
  `None` for the 0xFFFF sentinel) and `RunMetadata::analyzers`.

### Changed

- mzML output now has one `instrumentConfiguration` per analyzer used, each
  scan references its analyzer's configuration, and each spectrum carries an
  `acquisition event id` user parameter plus its `opentfraw.*` extra values as
  user parameters. With every extra field selected, mzML grows by roughly
  10-14% on the small-spectrum test files; `to_mzml(extra_fields=[])` or
  `ExtraFields::None` leaves the extras out.
- Python `scan()`/`iter_scans()` now read their metadata from
  `scan_metadata()`, the same derivation the mzML writer uses, so the two
  report the same values:
  - `collision_energy` falls back to the scan event's reaction energy when
    the trailer has none, as mzML already did. On the PRIDE test fixture this
    fills the value on all 894 MS2 scans, which were `None` before.
  - `precursor_mz` falls back to the trailer's isolation target before the
    scan event's reaction, as mzML already did.
  - On MS1 scans `charge`, `precursor_mz`, `isolation_width` and
    `collision_energy` are now `None`. They previously passed through trailer
    values that do not describe a precursor.
  - On SRM files `ms_level`, `polarity` and `scan_mode` now match mzML (2,
    `"+"` and `"centroid"`) instead of defaulting from the missing scan event.

## [1.5.0] - 2026-09-24

### Added

- Python `scan()`/`iter_scans()` dictionaries now carry `scan_event`,
  `scan_segment` and `data_size` (the scan index's event and segment indices
  and data packet size) and `scan_mode` (`"centroid"` or `"profile"`, from the
  scan event), all already decoded.

### Fixed

- Opening a file no longer fails with `unexpected end of file at offset 0x10`
  when the forward search for the scan-parameters schema meets a candidate
  that runs past the end of its search window. The candidate is skipped like
  any other that does not parse. Seen on short single-scan Orbitrap Exploris
  120 acquisitions: in a file with fewer than five scans no candidate matches
  the expected record size, so the first pass searches to the end of the
  window.
- Python `scan()`/`iter_scans()` `precursor_mz` now falls back to the scan
  event's first reaction when the trailer monoisotopic m/z is absent or zero,
  so MS2 scans whose trailer reports 0 no longer return `None` while their
  filter string shows the precursor.

## [1.4.1] - 2026-09-17

### Fixed

- `Profile::to_mz_intensity` applied the per-chunk fudge value as a frequency
  offset before conversion. It is an additive m/z correction applied after
  conversion; the old behaviour shifted Orbitrap profile m/z values by roughly
  1e-3 relative to the centroid peak list. Verified against centroid apexes
  across Q Exactive, HF-X, Exploris and Eclipse files.

## [1.4.0] - 2026-08-12

### Changed

- Adopt `openmassspec-core` 1.5.0. The new `SpectrumRecord`/`RunMetadata`
  `extra` and `acquisition_event_id` fields are defaulted (empty / `None`);
  no field is populated yet, so output is unchanged.

### Added

- Surfaced per-scan DIA and wideband flags in structured spectrum records and
  Python `scan()`/`iter_scans()` dictionaries. (#41)
- Added label headings and a heading-to-value mapping to Python `sample_info`,
  while retaining the existing ordered `user_labels` list. (#42)
- Added the Python `RawFile.ended` acquisition-end timestamp property. (#43)

## [1.3.7] - 2026-07-29

### Fixed

- Adapted to `openmassspec-core` 1.4.0's new `RunMetadata::acquisition_software_name`/
  `acquisition_software_version` fields (defaulted to `None` - this reader
  doesn't currently parse an Xcalibur software version string out of the
  RAW file's instrument method metadata). Bumped the declared
  `openmassspec-core` minimum to `"1.4.0"` to match. (#47)

## [1.3.6] - 2026-07-25

### Fixed

- Adapted to `openmassspec-core` 1.3.0's new `PrecursorInfo::ccs` and
  `RunMetadata::analyzers`/`instrument_serial_number` fields (defaulted,
  as none of the three are decoded here - Thermo instruments in this
  suite don't carry ion mobility).
- Declared `openmassspec-core` minimum was still `"1.2.0"`; now that the
  code needs 1.3.0's new fields to compile, bumped the declared minimum
  to `"1.3.0"` to match.

## [1.3.5] - 2026-07-20

### Security

- Length-prefixed reads and scan/error-log/scan-parameter counts read from
  a RAW file's headers are now checked against the file's actual remaining
  size before any allocation is attempted, instead of allocating first and
  letting the subsequent read fail. A crafted or corrupt file could
  previously declare an implausible count (e.g. a scan count derived from
  a bogus `last_scan` header field, or a peak/node count with no relation
  to the file's real size) and trigger a memory-exhaustion allocation
  before a single byte of the declared payload was read. (#26)
- Fixed several integer-overflow panics reachable from crafted/corrupt RAW
  files, found via the new fuzz harness (see below): u32 multiplication
  overflow in `PacketHeader` label-stream skip lengths, u32 addition
  overflow computing `num_scans` from `first_scan`/`last_scan`, u64
  addition overflow combining `data_addr` with a scan offset, and u32
  subtraction underflow converting a requested scan number to a scan-index
  offset when it fell below the file's declared `first_scan_number`. (#26)
- Added a `cargo-fuzz` harness (`crates/opentfraw/fuzz`) with two targets,
  `open` (`RawFileReader::open`) and `read_scan_peaks` (open + read every
  scan's peaks), and a 60-second smoke-test CI job gated on
  `crates/opentfraw/src/**` changing on pull requests. (#23, #26)

### Added

- `OpenTfRawSource::iter_chromatograms` (Sigilweaver/OpenTFRaw#39): wires the
  already-decoded per-scan chromatogram fields into
  `openmassspec_core::ChromatogramRecord`s so TIC, BPC, and SRM traces reach
  mzML output via the shared `<chromatogramList>` writer. Emits a total ion
  current chromatogram (`MS:1000235`) and a base-peak chromatogram
  (`MS:1000628`) from the scan index's `total_current` / `base_intensity`
  fields, and, for flat-peak SRM files (v63/v66), one selected reaction
  monitoring chromatogram (`MS:1000627`) per transition, grouping scans by
  `scan_event` with `precursor_mz` from the Q1 map and `product_mz` filled in
  only when a single Q3 window resolves unambiguously. No new binary parsing
  is involved. SRM chromatogram ids are disambiguated with the `scan_event`
  when two transitions share the same Q1/Q3 (e.g. a scheduled method
  re-monitoring the same pair across separate retention-time windows), since
  the indexed mzML writer keys its offset index by id. (contributed by
  @Nabejo)
- Unit tests for the pure-decode functions in `bytes.rs`, `header.rs`,
  `audit_tag.rs`, `generic_data.rs`, and `error_log.rs`, using hand-built
  byte fixtures (valid, truncated, and out-of-range cases). Also added
  regression tests in `reader.rs` and `scan_data.rs` for the allocation-cap
  and integer-overflow fixes above. (#23)
- `tests/` now has a pytest suite for the `opentfraw` Python bindings:
  a smoke test per `RawFile` method/property (peaks, profile,
  centroid_labels, scan, iter_scans, scan_filter, scan_parameters,
  status_log, error_log, controllers, instrument_method_text,
  sample_info, computer_name, controller_count, acquisition_date,
  created, to_mzml), asserting on shape/type/non-emptiness rather than
  exact values. A new `python-tests` CI job builds the extension with
  `maturin develop` and runs it against the same PRIDE RAW fixture
  `validate-mzml` already uses. (#21)
- CI now downloads a small corpus fixture (the same PRIDE PXD054004 LTQ
  FT file `validate-mzml` already uses) ahead of `cargo test`, so
  `crates/opentfraw/tests/conformance.rs` exercises a real decode path
  in CI instead of always skipping. Pilot for Sigilweaver/OpenMassSpec#5.

### Docs

- `docs/guide/reader.md`'s field table had drifted behind `RawFileReader`
  (listed 5 of 21 public fields). Regenerated the table from the struct,
  documented `controllers()`/`ControllerInfo`, and added a table for the
  scan-read methods (`read_scan`, `read_scan_labels`, `read_peaks_only`,
  `read_scan_flat`, `read_scan_srm_v66`) alongside `read_scan_peaks`. (#22)

### Fixed

- `to_msc_record` now populates `SpectrumRecord.faims_cv` from this
  crate's own `ScanParams::faims_cv()` decoding instead of hardcoding
  `None`. (#27)
- The workspace `openmassspec-core` dependency constraint was still
  `"1.0.0"`, even though `to_msc_record` has required the `faims_cv`
  field added in 1.2.0 since the previous release. A fresh resolution
  against 1.0.x or 1.1.x would fail to compile. Bumped the constraint
  to `"1.2.0"` to match what the code actually requires.

## [1.3.4] - 2026-07-15

### Fixed

- Bumped `openmassspec-core` to 1.2.0. That release added a required
  `SpectrumRecord.faims_cv` field, which broke this crate's build under
  any dependency resolution that picked up 1.2.0 (`to_msc_record`
  constructed the struct literal without it). Wiring real FAIMS CV data
  through (this crate's `ScanParams::faims_cv()` already decodes it) is
  tracked separately in #27; this release only restores the build.

## [1.3.3] - 2026-07-14

### Fixed

- `RunMetadata.start_timestamp` (mzML export) was hardcoded to `None`; it
  is now populated from `RawFileInfoPreamble::acquisition_date`, formatted
  as RFC 3339 via a new `acquisition_date_rfc3339()`. (#24)
- `RawFileInfoPreamble::acquisition_date()` previously only bounds-checked
  year/month/day (day against a flat 1-31), so out-of-range time-of-day
  fields (hour, minute, second, millisecond) or impossible dates (Feb 29
  on a non-leap year, Apr 31) were silently accepted and produced a wrong
  timestamp instead of `None`. All fields are now validated, including a
  leap-year-aware day-of-month bound.

## [1.3.2] - 2026-07-11

### Security

- Upgraded `pyo3` and `numpy` from 0.22 to 0.29, clearing RUSTSEC-2025-0020
  and RUSTSEC-2026-0177. The `cargo audit` CI job no longer needs to
  `--ignore` those advisories.

## [1.3.1] - 2026-07-10

### Changed

- Dependency renamed `openproteo-core` -> `openmassspec-core` (1.0.0),
  following the umbrella's rename from OpenProteo to OpenMassSpec.
  No behavioral change.
- `opentfraw-py` no longer opts out of the workspace's `unsafe_code = "forbid"`
  lint; it never contained an `unsafe` block, so this was a stale exception
  that had drifted out of sync with CONTRIBUTING.md's description of the
  policy. Also wires up the same `clippy::unwrap_used`/`expect_used` warn
  lint the core crate already carries.
- CI (`ci.yml`) now builds and tests on `windows-latest` in addition to
  Linux/macOS, matching the wheel targets `publish.yml` already ships.
- New `audit.yml` workflow runs `cargo audit` against the RustSec Advisory
  DB on dependency changes and weekly. Two pre-existing advisories against
  `pyo3` are temporarily ignored pending a version bump (#20).

### Internal

- `opentfraw-py`: extracted the repeated source-mutex-lock pattern (6 call
  sites) into a `RawFile::locked_source` helper.

## [1.3.0] - 2026-07-09

### Added

- `RawFile.sample_info` (Python): returns the sample-sheet / sequence-row
  metadata for the acquisition as a dict (`id`, `comment`, `vial`,
  `injection_volume`, `sample_weight`, `sample_volume`, `istd_amount`,
  `dilution_factor`, `user_labels`, `inst_method`, `proc_method`,
  `file_name`, `path`). The Rust core already decoded this
  (`RawFileReader::seq_row`); this exposes it to Python. (@Nabejo)
- `RawFile.error_log()` (Python): returns the acquisition error log as a
  list of `{"time": ..., "message": ...}` dicts, in log order (`time` is
  the acquisition-relative time in minutes). The Rust core already decoded
  this (`RawFileReader::error_log`); this exposes it to Python. (@Nabejo)
- `RawFile.status_log(scan_number)` (Python): returns the per-scan
  instrument status log as a `{label: value}` dict (or `None`). This is
  the instrument-state-over-time log (temperatures, voltages, pressures,
  ion counts, etc.), distinct from the trailer-extra values already
  surfaced by `scan_parameters()`. The Rust core already decoded these
  (`inst_log_record` / `GenericRecord`); this exposes them to Python.
  (@Nabejo)
- `RawFile.controllers()` (Python): returns a list of dicts (`index`,
  `is_ms_controller`, `controller_type`, `first_scan`, `last_scan`,
  `start_time`, `end_time`) enumerating every controller in a
  multi-detector RAW file (MS, UV, PDA, Analog channels alongside the
  main MS controller). Single-controller files (the common case) return
  a one-element list. The Rust core already decoded this
  (`RawFileReader::controllers`); this exposes it to Python. (@Nabejo)
- `RawFile.instrument_method_text()` (Python): best-effort extraction of
  the embedded acquisition method (UTF-16LE text/XML blob) from the RAW
  file's metadata region, or `None` if no suitable text block is found
  or no method was embedded. Distinct from `sample_info()`'s
  `inst_method` field, which is just the method file name. The Rust core
  already decoded this (`RawFileReader::instrument_method_text`); this
  exposes it to Python. (@Nabejo)
- `RawFile.computer_name`, `RawFile.controller_count`, and
  `RawFile.acquisition_date` (Python): surface the remaining fields of
  `RawFileReader::raw_file_info` that weren't already exposed indirectly
  through other bindings. `acquisition_date` is a Unix timestamp in
  seconds decoded from the raw-file-info preamble's discrete
  year/month/day/hour/minute/second/millisecond fields (new
  `RawFileInfoPreamble::acquisition_date` in the Rust core, using
  Howard Hinnant's public-domain civil-calendar arithmetic) - a
  different decoded timestamp from `RawFile.created` (the Xcalibur
  audit-tag FILETIME); the two are expected to agree since they record
  the same acquisition event, but come from independently-decoded
  fields. (@Nabejo)

## [1.2.1] - 2026-07-06

### Changed

- PyPI package now declares `keywords` (`mass-spectrometry`, `thermo`,
  `raw`, `proteomics`, `orbitrap`) so the package is findable via PyPI
  search; previously only the crates.io side had them.

## [1.2.0] - 2026-06-23

### Added

- `RawFile.profile(scan_number)` (Python): returns the raw profile spectrum as
  `(mz, intensity)` NumPy arrays, converting the frequency-domain bins via the
  scan event's calibration coefficients. The Rust core already decoded profile
  data (`ScanDataPacket.profile`, `Profile::to_mz_intensity`); this exposes it to
  Python, which previously surfaced centroids only. (@oskarsari)
- Per-peak FT label data decoding for PacketHeader scans. The previously
  skipped descriptor / unknown / triplet streams are now decoded:
  `ScanDataPacket` gains `resolutions` (per-peak resolution) and
  `noise_nodes` (the noise-vs-m/z function), plus `noise_at(mz)` to
  interpolate per-peak noise/baseline. New `RawFileReader::read_scan_labels`
  reads peaks + labels while skipping the profile signal, and the Python
  binding exposes `RawFile.centroid_labels(scan_number)` returning
  `mz`/`intensity`/`resolution`/`noise`/`baseline`/`signal_to_noise` arrays.
  (@oskarsari)
- `RawFile.scan_parameters(scan_number)` (Python): returns the per-scan generic
  ("trailer") parameters as a `{label: value}` dict (or `None`). Keys are the
  instrument's own labels (e.g. `"HCD Energy V:"`, `"MS2 Isolation Width:"`);
  values keep their stored type. The Rust core already decoded these (`scan_parameters` /
  `GenericRecord`); this surfaces them to Python. (@oskarsari)
- `RawFile.created`: file creation (acquisition start) time as a Unix timestamp
  in seconds, read from the Xcalibur audit tag (a Windows FILETIME). The Rust
  core already parses this (`header.audit_start.time`); the bindings did not
  surface it. Note: Thermo records the instrument's local wall-clock there with
  no timezone, so interpreting the value as UTC reproduces that local wall-clock
  rather than a true UTC instant. (@oskarsari)
- `Error::UnsupportedOperation` variant for operations that require a specific
  scan-data format (e.g. `read_scan_labels` on a TSQ/SRM file).

### Fixed

- Orbitrap Exploris scan events: the frequency->m/z calibration coefficients
  and the MS2 precursor m/z are now decoded. The nparam/coefficients block is
  read immediately after the scan-window FractionCollector (offset 80 for the
  offset-64 FC family) instead of a fixed `body_size - 64`, which missed it on
  Exploris (body_size 136) and left the profile m/z mis-converted. Dependent
  MS2 scans whose reaction record starts at body offset 4 (Exploris) now have
  their precursor m/z and activation energy recovered. Q Exactive / Fusion
  decoding is unchanged. (@oskarsari)
- `profile()` and `centroid_labels()` now return a clear error when called on
  TSQ/SRM files instead of attempting to parse flat-peak data as a PacketHeader.

## [1.1.0] - 2026-05-31

### Added

- `CITATION.cff`: author identity (Nathan Riley + ORCID) and a
  scaffolded `identifiers:` block ready for the Zenodo concept DOI.
- `CONTRIBUTING.md`.
- Docusaurus build job in CI.

### Changed

- **Panic surface eliminated (WP17).** Parsers no longer call
  `unwrap()` in production code: a new `bytes` helper module
  (`read_u32/f64_le`) returns `Error::UnexpectedEof { offset,
  needed }`, and a `find_map` closure now uses `.ok()?` to preserve
  `Option`. Library crate carries
  `#![cfg_attr(not(test), warn(clippy::unwrap_used,
  clippy::expect_used))]`.
- Manifest hygiene (WP13): `homepage` set to <https://sigilweaver.app>
  and `documentation` link added.
- README badge block unified across the Sigilweaver portfolio.

## [1.0.6] - 2026-05-21

### Changed

- Depend on `openproteo-core = "1.0.0"` (was `0.1.0`, yanked).
- MSRV bumped from 1.75 to 1.85 (tracks `openproteo-core 1.0.0`).

## [1.0.5] - 2026-05-18

### Changed

- Depend on `openproteo-core = "0.1.0"` from crates.io (no source change;
  workspace dependency now carries an explicit registry version so the
  crate can be published).
- `SECURITY.md` added; coordinated-disclosure contact documented.

## [1.0.4] - 2026-05-17

### Changed

- Restructured to a Cargo workspace layout. The library crate is now at
  `crates/opentfraw/` and the Python bindings crate at
  `crates/opentfraw-py/`. The `pyproject.toml` is now at the repository
  root. No public API changes.

## [1.0.3] - 2026-05-17

### Fixed

- `python/pyproject.toml`: revert `readme` to `"README.md"` and restore
  `python/README.md` stub. Maturin sdist packaging prohibits `..` in
  archive paths, causing the 1.0.2 sdist build to fail on CI.

## [1.0.2] - 2026-05-17

### Changed

- Docs and source comments: replace em-dashes, en-dashes, smart quotes,
  and ellipsis characters with ASCII equivalents.

## [1.0.1] - 2026-05-17

### Changed

- README: standardize structure and docs link format (consistent with
  OpenTimsTDF and OpenWRaw).

## [1.0.0] - 2026-05-17

First stable release. The public API of `opentfraw` is now considered
stable and will follow semantic versioning. Format coverage is unchanged
from 0.1.0 (LTQ FT, Q Exactive HF, Orbitrap Fusion Lumos, Orbitrap
Exploris 480, TSQ Vantage, TSQ Quantiva, TSQ Altis).

### Added

- `ATTRIBUTION.md` (replaces `CREDITS.md`): tracks third-party notices for
  bundled data and vendored code.
- `publish.yml` GitHub Actions workflow: publishes the `opentfraw` crate
  to crates.io and the Python wheel to PyPI via OIDC Trusted Publishing
  on every `v*` tag push.

### Changed

- CI migrated from WarpBuild runners to standard GitHub-hosted
  (`ubuntu-latest`, `macos-latest`, `windows-latest`).
- Removed files that did not belong in the repository, including the
  `corpus/mzml/` binary corpus, from history (git history rewritten; total
  size reduced from ~1.5 GB to ~660 KB).
- Removed "Pure-Rust" marketing language from `README.md` and related
  documentation (Python bindings use PyO3/maturin which pulls in a C
  compiler at build time).
- Renamed `CREDITS.md` to `ATTRIBUTION.md`.

## [0.1.0] - 2026-05-16

### Added

- Rust parser for the Thermo Fisher RAW mass spectrometry file
  format, no native or system dependencies.
- Reader API for top-level structures: `FileHeader`, `AuditTag`,
  `SeqRow`, `InjectionData`, `ASInfo`, `RawFileInfo`, `InstID`,
  `RunHeader`, `SampleInfo`.
- Per-scan API: scan-index entries, packet headers, profile chunks,
  centroid peaks, scan events, scan parameters (generic records).
- Error log and instrument log decoders.
- Robust instrument-model detection via byte scan.
- Frequency-to-m/z conversion using the per-segment calibration table.
- `examples/dump.rs`: dump the contents of a RAW file as plain text.
- `examples/to_mzml.rs`: convert a RAW file to mzML (centroid or
  profile; optionally indexed).
- Exercised on a multi-instrument PRIDE corpus (LTQ FT, Q Exactive HF,
  Orbitrap Fusion Lumos, Orbitrap Exploris 480, TSQ Vantage, TSQ
  Quantiva, TSQ Altis); mzML output checked for structural conformance
  against the PSI-MS mzML schema.
- Optional Python bindings (`opentfraw-py`, not published to crates.io).
- Format specification under `docs/docs/format/`.

### Out of scope

- Methods file (`MethodFile`) deep parse beyond byte-level layout.

[1.0.1]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v1.0.1
[1.0.0]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v1.0.0
[0.1.0]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v0.1.0
