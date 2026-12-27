#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]
//! Python bindings for OpenTFRaw.
//!
//! Exposes `opentfraw.RawFile`, an ergonomic Python class that loads a
//! Thermo `.raw` file once and serves per-scan metadata and peak arrays
//! as NumPy arrays suitable for downstream analysis (pandas, pyteomics,
//! scikit-learn, ...).
//!
//! Build with:
//!
//! ```bash
//! maturin develop --release
//! python -c "import opentfraw; print(opentfraw.__doc__)"
//! ```

use std::ffi::CString;
use std::fs::File;
use std::io::BufReader;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{
    mpsc::{sync_channel, Receiver},
    Mutex,
};

use ::opentfraw::extra::{extra_field_keys, scan_extras};
use ::opentfraw::generic_data::GenericValue;
use ::opentfraw::mzml::OpenTfRawSource;
use ::opentfraw::scan_filter::activation_str;
use ::opentfraw::ExtraFields;
use ::opentfraw::{scan_metadata, PeakCountCheck, Polarity, RawFileReader, ScanMetadata};
use numpy::{PyArray1, ToPyArray};
use openmassspec_core::{
    Check, Leniency, RecordErrorPolicy, SpectrumRecord, SpectrumSource, WriteOptions,
};
use pyo3::exceptions::{PyIOError, PyIndexError, PyRuntimeError, PyUserWarning, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use pyo3::IntoPyObjectExt;

/// Spectrum record as a dict. `total_ion_current` and `base_peak_*` carry the
/// effective values, matching `openmassspec_io.Spectrum`; the vendor-reported
/// values stay under `reported_*`. Peak arrays bypass JSON, which would turn
/// NaN into `None` and is slow for large spectra.
fn record_object(py: Python<'_>, mut rec: SpectrumRecord) -> PyResult<Py<PyAny>> {
    let tic = rec.effective_tic();
    let base_peak = rec.effective_base_peak();
    let mz = std::mem::take(&mut rec.mz);
    let intensity = std::mem::take(&mut rec.intensity);
    let mobility = rec.inv_mobility_per_peak.take();
    let obj = json_object(py, &rec)?;
    let d = obj.bind(py);
    d.set_item("mz", mz)?;
    d.set_item("intensity", intensity)?;
    d.set_item("inv_mobility_per_peak", mobility)?;
    d.set_item("total_ion_current", tic)?;
    d.set_item("base_peak_mz", base_peak.map(|p| p.0))?;
    d.set_item("base_peak_intensity", base_peak.map(|p| p.1))?;
    Ok(obj)
}

fn json_object<T: serde::Serialize>(py: Python<'_>, value: &T) -> PyResult<Py<PyAny>> {
    let mut value =
        serde_json::to_value(value).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    normalize_record_json(&mut value);
    let json = serde_json::to_string(&value).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    Ok(py.import("json")?.call_method1("loads", (json,))?.unbind())
}

fn normalize_record_json(value: &mut serde_json::Value) {
    if let serde_json::Value::Object(fields) = value {
        if fields.contains_key("native_id") || fields.contains_key("source_file_name") {
            fields
                .entry("extra")
                .or_insert_with(|| serde_json::json!({}));
        }
        if fields.contains_key("native_id") {
            for (source, alias) in [
                ("total_ion_current", "reported_total_ion_current"),
                ("base_peak_mz", "reported_base_peak_mz"),
                ("base_peak_intensity", "reported_base_peak_intensity"),
            ] {
                if let Some(reported) = fields.get(source).cloned() {
                    fields.insert(alias.to_string(), reported);
                }
            }
        }
        for (key, field) in fields {
            match key.as_str() {
                "polarity" | "scan_mode" | "analyzer" | "activation" => {
                    if let Some(text) = field.as_str() {
                        *field = serde_json::Value::String(text.to_ascii_lowercase());
                    }
                }
                "mobility_array_kind" => {
                    if let Some(text) = field.as_str() {
                        let normalized = match text {
                            "InverseReducedVsPerCm2" => "inverse_reduced_k0",
                            "DriftTimeMilliseconds" => "drift_time_ms",
                            other => other,
                        };
                        *field = serde_json::Value::String(normalized.to_string());
                    }
                }
                "analyzers" => {
                    if let Some(items) = field.as_array_mut() {
                        for item in items {
                            if let Some(text) = item.as_str() {
                                *item = serde_json::Value::String(text.to_ascii_lowercase());
                            }
                        }
                    }
                }
                _ => normalize_record_json(field),
            }
        }
    }
}

/// Bounded stream of canonical spectrum records.
#[pyclass(module = "opentfraw")]
struct RecordIter {
    // `None` marks a complete stream, so a closed channel without it means
    // the decode thread died. `Err` carries a scan decode failure.
    receiver: Mutex<Receiver<Option<Result<SpectrumRecord, String>>>>,
    finished: bool,
}

#[pymethods]
impl RecordIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        if slf.finished {
            return Ok(None);
        }
        let receiver = &slf.receiver;
        let message = py.detach(|| {
            receiver
                .lock()
                .map_err(|_| "record stream lock poisoned")?
                .recv()
                .map_err(|_| "record decode thread ended without a result")
        });
        match message {
            Ok(Some(Ok(rec))) => record_object(py, rec).map(Some),
            Ok(Some(Err(error))) => {
                slf.finished = true;
                Err(PyIOError::new_err(error))
            }
            Ok(None) => {
                slf.finished = true;
                Ok(None)
            }
            Err(error) => {
                slf.finished = true;
                Err(PyRuntimeError::new_err(error))
            }
        }
    }
}

/// Translate an `opentfraw::Error` into a Python exception.
fn to_py_err(e: ::opentfraw::Error) -> PyErr {
    PyIOError::new_err(format!("{e}"))
}

/// Convert a generic (trailer) value to a Python object, preserving its type.
fn generic_value_to_py(py: Python<'_>, value: &GenericValue) -> PyResult<Py<PyAny>> {
    Ok(match value {
        GenericValue::Gap => py.None(),
        GenericValue::Int8(x) => (*x).into_py_any(py)?,
        GenericValue::Bool(x) => (*x).into_py_any(py)?,
        GenericValue::UInt8(x) => (*x).into_py_any(py)?,
        GenericValue::Int16(x) => (*x).into_py_any(py)?,
        GenericValue::UInt16(x) => (*x).into_py_any(py)?,
        GenericValue::Int32(x) => (*x).into_py_any(py)?,
        GenericValue::UInt32(x) => (*x).into_py_any(py)?,
        GenericValue::Float32(x) => (*x).into_py_any(py)?,
        GenericValue::Float64(x) => (*x).into_py_any(py)?,
        GenericValue::String(s) => s.into_py_any(py)?,
        other => {
            return Err(PyValueError::new_err(format!(
                "unsupported generic value type: {other:?}"
            )))
        }
    })
}

/// Loaded Thermo RAW file.
///
/// Parameters
/// ----------
/// path : str
///     Path to a `.raw` file.
///
/// Attributes
/// ----------
/// num_scans : int
///     Total number of scans.
/// first_scan : int
///     Scan number of the first scan (usually 1).
/// last_scan : int
///     Scan number of the last scan.
/// instrument_model : str | None
///     Detected instrument model name (e.g. `"Orbitrap Fusion Lumos"`).
/// created : float | None
///     File creation (acquisition start) time as a Unix timestamp in seconds,
///     or `None` if absent. See the getter for the timezone caveat.
/// ended : float | None
///     Acquisition end time as a Unix timestamp in seconds, or `None` if
///     absent. It has the same timezone caveat as ``created``.
/// sample_info : dict
///     Sample-sheet / sequence-row metadata for this acquisition. See the
///     getter for the full set of keys.
/// computer_name : str
///     The acquisition workstation's computer name.
/// controller_count : int
///     Number of controllers in the file (MS plus any auxiliary detectors).
/// acquisition_date : float | None
///     Acquisition timestamp as a Unix timestamp in seconds, or `None` if
///     absent. See the getter for how this relates to `created`.
///
/// Methods
/// -------
/// instrument_method_text() : str | None
///     Best-effort extraction of the embedded acquisition method text, or
///     `None` if absent. Distinct from ``sample_info()["inst_method"]``,
///     which is just the method file name.
///
/// Example
/// -------
/// ```python
/// import opentfraw
/// raw = opentfraw.RawFile("experiment.raw")
/// for scan in raw.iter_scans():
///     if scan["ms_level"] == 2:
///         mz, intensity = scan["mz"], scan["intensity"]
///         ...
/// raw.to_mzml("experiment.mzML")
/// ```
#[pyclass(name = "RawFile", module = "opentfraw")]
struct RawFile {
    path: PathBuf,
    reader: RawFileReader,
    // A second handle used for scan-data reads. Wrapped in a Mutex so the
    // class is thread-safe from Python's perspective even though the PyO3
    // runtime already holds the GIL.
    source: Mutex<BufReader<File>>,
}

impl RawFile {
    /// Lock the second file handle used for on-demand scan-data reads.
    fn locked_source(&self) -> PyResult<std::sync::MutexGuard<'_, BufReader<File>>> {
        self.source
            .lock()
            .map_err(|_| PyIOError::new_err("internal error: source mutex poisoned"))
    }

    /// The frequency-to-m/z coefficients of `scan_number`'s scan event, as the
    /// profile accessors use them. Empty for ITMS / already-m/z-domain scans,
    /// in which case `to_mz_intensity` passes the profile axis through.
    /// `method` names the caller in the error for formats without profiles.
    fn profile_coefficients(&self, method: &str, scan_number: u32) -> PyResult<Vec<f64>> {
        use ::opentfraw::scan_format::ScanDataFormat;
        if self.reader.scan_format == ScanDataFormat::GcV66 {
            return Err(PyValueError::new_err(format!(
                "{method}() is unavailable for TSQ 8000 Evo full scans. Use peaks() for the stored centroids."
            )));
        }
        if self.reader.scan_format != ScanDataFormat::PacketHeader {
            return Err(PyValueError::new_err(format!(
                "{method}() is only available for PacketHeader files (Orbitrap/ion-trap); \
                 this file uses a flat-peak SRM format"
            )));
        }
        let first = self.first_scan();
        let idx = scan_number.checked_sub(first).ok_or_else(|| {
            PyIndexError::new_err(format!("scan {scan_number} < first scan {first}"))
        })? as usize;
        Ok(self
            .reader
            .scan_events
            .get(idx)
            .map(|e| e.coefficients().to_vec())
            .unwrap_or_default())
    }
}

#[pymethods]
impl RawFile {
    /// Canonical run metadata used by the Rust mzML writer.
    fn run_info(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut file = self.locked_source()?;
        let filename = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source = OpenTfRawSource::new(&self.reader, &mut *file, &filename, false);
        json_object(py, &source.run_metadata())
    }

    /// Canonical TIC, BPC, and transition chromatograms.
    fn read_chromatograms(&self, py: Python<'_>) -> PyResult<Vec<Py<PyAny>>> {
        let mut file = self.locked_source()?;
        let filename = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut source = OpenTfRawSource::new(&self.reader, &mut *file, &filename, false);
        source
            .iter_chromatograms()
            .map(|rec| {
                let rec = rec.map_err(|e| PyIOError::new_err(e.to_string()))?;
                json_object(py, &rec)
            })
            .collect()
    }

    /// Stream full canonical spectrum records with a two-record buffer.
    ///
    /// A TSQ Vantage scan whose peak count was recovered from the scan index
    /// or is unverified has ``opentfraw.peak_count_recovered`` or
    /// ``opentfraw.peak_count_unverified`` (``"true"``) in its ``extra``.
    ///
    /// Raises ``OSError`` at the first scan that cannot be decoded; the
    /// stream ends there.
    fn iter_records(&self) -> PyResult<RecordIter> {
        let path = self.path.clone();
        let raw = RawFileReader::open_path(&path).map_err(to_py_err)?;
        let file = File::open(&path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let (sender, receiver) = sync_channel(2);
        std::thread::spawn(move || {
            let mut file = BufReader::new(file);
            let filename = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut source = OpenTfRawSource::new(&raw, &mut file, &filename, false);
            for record in source.iter_spectra() {
                let failed = record.is_err();
                if sender
                    .send(Some(record.map_err(|e| e.to_string())))
                    .is_err()
                    || failed
                {
                    return;
                }
            }
            let _ = sender.send(None);
        });
        Ok(RecordIter {
            receiver: Mutex::new(receiver),
            finished: false,
        })
    }

    #[new]
    fn new(path: &str) -> PyResult<Self> {
        let p = PathBuf::from(path);
        let reader = RawFileReader::open_path(&p).map_err(to_py_err)?;
        let file = File::open(&p).map_err(|e| PyIOError::new_err(e.to_string()))?;
        Ok(Self {
            path: p,
            reader,
            source: Mutex::new(BufReader::new(file)),
        })
    }

    #[getter]
    fn path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    #[getter]
    fn num_scans(&self) -> u32 {
        self.reader.num_scans
    }

    #[getter]
    fn first_scan(&self) -> u32 {
        self.reader.run_header.sample_info.first_scan_number
    }

    #[getter]
    fn last_scan(&self) -> u32 {
        self.first_scan() + self.num_scans().saturating_sub(1)
    }

    /// Why the instrument status log could not be decoded, or ``None`` when
    /// it was.
    #[getter]
    fn status_log_error(&self) -> Option<String> {
        self.reader.status_log_error().map(str::to_string)
    }

    #[getter]
    fn instrument_model(&self) -> Option<String> {
        self.reader.instrument_model.map(|s| s.to_string())
    }

    /// File creation (acquisition start) time as a Unix timestamp, in seconds,
    /// or `None` if the file carries no audit timestamp.
    ///
    /// Read from the Xcalibur audit tag (a Windows FILETIME). Note: Thermo
    /// records the instrument's local wall-clock here with no timezone, so
    /// interpreting the value as UTC reproduces that local wall-clock (e.g.
    /// `datetime.fromtimestamp(raw.created, timezone.utc)`); it is not a true
    /// UTC instant.
    #[getter]
    fn created(&self) -> Option<f64> {
        let t = self.reader.header.audit_start.time;
        // Exact sentinel: read_windows_filetime returns Ok(0.0) only when ft == 0.
        if t == 0.0 {
            None
        } else {
            Some(t)
        }
    }

    /// Acquisition end time as a Unix timestamp, in seconds, or `None` if the
    /// file carries no end audit timestamp.
    ///
    /// Like :attr:`created`, this is an instrument-local wall-clock value with
    /// no recorded timezone, represented as though it were UTC.
    #[getter]
    fn ended(&self) -> Option<f64> {
        let t = self.reader.header.audit_end.time;
        if t == 0.0 {
            None
        } else {
            Some(t)
        }
    }

    /// Sample-sheet / sequence-row metadata for this acquisition, as a dict.
    ///
    /// Keys
    /// ----
    /// id : str
    /// comment : str
    /// vial : str
    /// injection_volume : float
    /// sample_weight : float
    /// sample_volume : float
    /// istd_amount : float
    /// dilution_factor : float
    /// user_labels : list[str]  (the 5 user-defined label values)
    /// label_headings : list[str]  (the corresponding 5 headings)
    /// user_labels_by_heading : dict[str, str]  (headings paired with values)
    /// inst_method : str  (instrument method file name)
    /// proc_method : str  (processing method file name)
    /// file_name : str  (original file name at acquisition time)
    /// path : str  (original file path at acquisition time)
    ///
    /// The Rust core already decodes this (`RawFileReader::seq_row`); this
    /// surfaces it to Python.
    #[getter]
    fn sample_info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let seq_row = &self.reader.seq_row;
        let d = PyDict::new(py);
        d.set_item("id", &seq_row.id)?;
        d.set_item("comment", &seq_row.comment)?;
        d.set_item("vial", &seq_row.vial)?;
        d.set_item("row_number", seq_row.injection.row_number)?;
        d.set_item("injection_vial", &seq_row.injection.vial)?;
        d.set_item("injection_volume", seq_row.injection.injection_volume)?;
        d.set_item("sample_weight", seq_row.injection.sample_weight)?;
        d.set_item("sample_volume", seq_row.injection.sample_volume)?;
        d.set_item("istd_amount", seq_row.injection.istd_amount)?;
        d.set_item("dilution_factor", seq_row.injection.dilution_factor)?;
        d.set_item("user_labels", &seq_row.user_labels)?;
        let label_headings = &self.reader.raw_file_info.label_headings;
        d.set_item("label_headings", label_headings)?;
        let labels_by_heading = PyDict::new(py);
        for (heading, value) in label_headings.iter().zip(&seq_row.user_labels) {
            labels_by_heading.set_item(heading, value)?;
        }
        d.set_item("user_labels_by_heading", labels_by_heading)?;
        d.set_item("inst_method", &seq_row.inst_method)?;
        d.set_item("proc_method", &seq_row.proc_method)?;
        d.set_item("file_name", &seq_row.file_name)?;
        d.set_item("path", &seq_row.path)?;
        Ok(d)
    }

    /// The acquisition workstation's computer name.
    #[getter]
    fn computer_name(&self) -> String {
        self.reader.raw_file_info.computer_name.clone()
    }

    /// Number of controllers in the file (MS plus any auxiliary detectors
    /// such as UV, PDA, or Analog channels). 1 for the common
    /// single-controller case; see :meth:`controllers` for full per-controller
    /// detail.
    #[getter]
    fn controller_count(&self) -> u32 {
        self.reader.raw_file_info.preamble.controller_count
    }

    /// Acquisition timestamp as a Unix timestamp, in seconds, or `None` if
    /// absent or out of range.
    ///
    /// Decoded from the raw-file-info preamble's year/month/day/hour/minute/
    /// second/millisecond fields - a different decoded timestamp from
    /// :attr:`created` (which reads the Xcalibur audit tag/FILETIME). The two
    /// are expected to agree since they record the same acquisition event,
    /// but come from independently-decoded fields, so a file may carry
    /// different values in the two. Like
    /// `created`, this is the instrument's local wall-clock time with no
    /// timezone, so interpreting the value as UTC reproduces that local
    /// wall-clock rather than a true UTC instant.
    #[getter]
    fn acquisition_date(&self) -> Option<f64> {
        self.reader.raw_file_info.preamble.acquisition_date()
    }

    fn __len__(&self) -> usize {
        self.num_scans() as usize
    }

    fn __repr__(&self) -> String {
        format!(
            "RawFile(path={:?}, num_scans={}, instrument={:?})",
            self.path.to_string_lossy(),
            self.num_scans(),
            self.instrument_model()
        )
    }

    /// Return the scan filter string for `scan_number`, or `None` if the
    /// scan is out of range. The grammar is documented in the format
    /// reference (Scan Event, Filter Line Construction).
    fn scan_filter(&self, scan_number: u32) -> Option<String> {
        self.reader.scan_filter(scan_number)
    }

    /// Return the acquisition error log as a list of
    /// ``{"time": ..., "message": ...}`` dicts, in log order.
    ///
    /// ``time`` is the acquisition-relative time in minutes; ``message`` is
    /// the instrument-reported error text. The Rust core already decodes
    /// this (`RawFileReader::error_log`); this surfaces it to Python.
    fn error_log<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for entry in &self.reader.error_log {
            let d = PyDict::new(py);
            d.set_item("time", entry.time)?;
            d.set_item("message", &entry.message)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// Return the per-scan generic ("trailer") parameters for `scan_number` as
    /// a ``{label: value}`` dict, or ``None`` if the scan has no parameter
    /// record. Keys are the instrument's own labels as stored in the file
    /// (e.g. ``"HCD Energy V:"``, ``"MS2 Isolation Width:"``,
    /// ``"Ion Injection Time (ms):"``) and values
    /// keep their stored type (str / int / float / bool / None for absent entries). The core already
    /// decodes these; this surfaces them to Python.
    fn scan_parameters<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        match self.reader.scan_parameters(scan_number) {
            None => Ok(None),
            Some(record) => {
                let d = PyDict::new(py);
                for (label, value) in &record.values {
                    d.set_item(label, generic_value_to_py(py, value)?)?;
                }
                Ok(Some(d))
            }
        }
    }

    /// Return the instrument status-log record in effect for `scan_number`
    /// as a ``{label: value}`` dict: the last record written at or before
    /// the scan's start time. ``None`` if the scan is out of range or
    /// precedes the first record. This is the instrument-state-over-time log
    /// (temperatures, voltages, pressures, etc.), written every few seconds
    /// rather than once per scan, and distinct from the trailer-extra values
    /// returned by :meth:`scan_parameters`. Values keep their stored type
    /// (str / int / float / bool / None for absent entries).
    ///
    /// Raises ``ValueError`` when the file's status log could not be decoded
    /// (see :attr:`status_log_error`).
    fn status_log<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(e) = self.reader.status_log_error() {
            return Err(PyValueError::new_err(format!(
                "status log not decoded: {e}"
            )));
        }
        match self.reader.inst_log_record(scan_number) {
            None => Ok(None),
            Some(record) => {
                let d = PyDict::new(py);
                for (label, value) in &record.values {
                    d.set_item(label, generic_value_to_py(py, value)?)?;
                }
                Ok(Some(d))
            }
        }
    }

    /// Read centroided peaks for `scan_number` and return
    /// `(mz: numpy.float64[:], intensity: numpy.float32[:])`.
    ///
    /// Works on every file type (Orbitrap/ion-trap and TSQ/SRM). Profile
    /// data is skipped for speed; use :meth:`profile` for the raw profile
    /// signal and :meth:`centroid_labels` for per-peak label data.
    ///
    /// A TSQ Vantage (format version 63) record does not state its peak
    /// count. When the default count disagrees with the scan index, the one
    /// count that agrees is used and a ``UserWarning`` says so; when no
    /// single count agrees the default peaks are returned, which may hold
    /// non-finite or descending m/z, and a ``UserWarning`` says they are
    /// unverified.
    fn peaks<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<(Bound<'py, PyArray1<f64>>, Bound<'py, PyArray1<f32>>)> {
        let (peaks, check) = {
            let mut src = self.locked_source()?;
            self.reader
                .read_peaks_only_checked(&mut *src, scan_number)
                .map_err(to_py_err)?
        };
        let file_name = self.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        match check {
            PeakCountCheck::Recovered => warn_user(
                py,
                &format!(
                    "scan {scan_number} of {file_name}: the peak count was recovered from the \
                     scan index (the default count disagreed with it)"
                ),
            )?,
            PeakCountCheck::Unverified => warn_user(
                py,
                &format!(
                    "scan {scan_number} of {file_name}: the peak count is unverified (the \
                     default count disagrees with the scan index and no single other count \
                     agrees); m/z may be non-finite or descending"
                ),
            )?,
            _ => {}
        }
        let mz: Vec<f64> = peaks.iter().map(|p| p.mz as f64).collect();
        let intensity: Vec<f32> = peaks.iter().map(|p| p.abundance).collect();
        Ok((mz.to_pyarray(py), intensity.to_pyarray(py)))
    }

    /// Read the **profile** (raw, non-centroided) spectrum for `scan_number` and
    /// return `(mz: numpy.float64[:], intensity: numpy.float64[:])`.
    ///
    /// The frequency-domain profile bins are converted to m/z using the scan
    /// event's calibration coefficients. Requires a PacketHeader file.
    /// Centroid-only scans in these files return empty arrays.
    /// If the scan event carries a calibration
    /// layout opentfraw does not recognise, the m/z values are ``NaN`` rather
    /// than unconverted frequencies. This decodes the full profile, so it is
    /// slower than :meth:`peaks`; use it only when the raw profile is needed.
    fn profile<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<(Bound<'py, PyArray1<f64>>, Bound<'py, PyArray1<f64>>)> {
        let coefficients = self.profile_coefficients("profile", scan_number)?;

        let mut src = self.locked_source()?;
        let packet = self
            .reader
            .read_scan(&mut *src, scan_number)
            .map_err(to_py_err)?;

        let (mz, intensity): (Vec<f64>, Vec<f64>) = match packet.profile {
            Some(profile) => profile.to_mz_intensity(&coefficients).into_iter().unzip(),
            None => (Vec::new(), Vec::new()),
        };
        Ok((mz.to_pyarray(py), intensity.to_pyarray(py)))
    }

    /// Read how the **profile** of `scan_number` is stored: where each chunk
    /// sits on the scan's frequency axis and the m/z correction stored with
    /// it. Requires a PacketHeader file. Returns ``None`` for scans
    /// with no stored profile in these files.
    ///
    /// The dict holds:
    ///
    /// - ``first_value`` : float, the axis value of bin 0
    /// - ``step`` : float, the axis spacing of one bin
    /// - ``nbins`` : int, the bin count recorded in the profile header
    /// - ``first_bin`` : uint32, per chunk, the bin of its first point
    /// - ``n_points`` : uint32, per chunk, its number of points
    /// - ``fudge`` : float32, per chunk, the stored m/z correction, ``NaN``
    ///   where the packet layout stores none
    /// - ``coefficients`` : float64, the scan event's frequency-to-m/z
    ///   coefficients, the same ones :meth:`profile` uses
    ///
    /// Point ``j`` of chunk ``i`` sits at
    /// ``first_value + (first_bin[i] + j) * step``. On the FT files tested
    /// that is a frequency in kHz and ``step`` is negative, so m/z rises
    /// with the bin. :meth:`profile` returns the chunks' points in this
    /// order, so ``numpy.cumsum(n_points)[:-1]`` splits its arrays per
    /// chunk, and each of its m/z values is that axis value converted with
    /// ``coefficients``, plus the chunk's ``fudge``. Where ``coefficients``
    /// is empty, the axis is m/z already and nothing is converted.
    ///
    /// This reads the whole scan packet, like :meth:`profile`, but returns
    /// no signal.
    fn profile_chunks<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let coefficients = self.profile_coefficients("profile_chunks", scan_number)?;

        let packet = {
            let mut src = self.locked_source()?;
            self.reader
                .read_scan(&mut *src, scan_number)
                .map_err(to_py_err)?
        };
        let Some(profile) = packet.profile else {
            return Ok(None);
        };

        let k = profile.chunks.len();
        let mut first_bin = Vec::with_capacity(k);
        let mut n_points = Vec::with_capacity(k);
        let mut fudge = Vec::with_capacity(k);
        for chunk in &profile.chunks {
            first_bin.push(chunk.first_bin);
            // The length was stored as a u32 in the packet, so it fits.
            n_points.push(chunk.signal.len() as u32);
            fudge.push(chunk.fudge.unwrap_or(f32::NAN));
        }

        let d = PyDict::new(py);
        d.set_item("first_value", profile.first_value)?;
        d.set_item("step", profile.step)?;
        d.set_item("nbins", profile.nbins)?;
        d.set_item("first_bin", first_bin.to_pyarray(py))?;
        d.set_item("n_points", n_points.to_pyarray(py))?;
        d.set_item("fudge", fudge.to_pyarray(py))?;
        d.set_item("coefficients", coefficients.to_pyarray(py))?;
        Ok(Some(d))
    }

    /// Read per-peak FT label data for `scan_number`.
    ///
    /// Returns a dict of equal-length NumPy arrays aligned with the centroid
    /// peak list:
    ///
    /// - ``mz`` : float64
    /// - ``intensity`` : float32
    /// - ``resolution`` : float32
    /// - ``noise`` : float32
    /// - ``baseline`` : float32
    /// - ``signal_to_noise`` : float32
    ///   (``(intensity - baseline) / (noise - baseline)``)
    /// - ``descriptor`` : uint32
    ///
    /// ``noise`` and ``baseline`` are the second and third f32 of each
    /// ``(m/z, noise, baseline)`` node in the scan's triplet stream, which
    /// follows the centroid peak list. The per-peak value is the linear
    /// interpolation of those nodes at the peak m/z. The names are an
    /// unconfirmed reading of the stored values: no public source documents
    /// what they measure, so treat them as raw stored values.
    ///
    /// ``signal_to_noise`` is computed by this library from ``intensity``,
    /// ``noise`` and ``baseline``. The formula was matched against vendor
    /// software output and is not taken from a public source. It is ``NaN``
    /// where ``noise - baseline`` is not positive.
    ///
    /// ``descriptor`` is the word stored for each centroid in the stream
    /// that follows the peak list, unchanged. As far as the files show:
    /// bits 0-19 are the peak's zero-based position in the peak list (and
    /// the index of its profile chunk, where a profile is stored); bit 21 is
    /// set on the centroid of a lock mass found in the scan; bits 24 and up
    /// hold a number that reads as an assigned charge state, 0 on most
    /// peaks. Bits 20, 22 and 23 are set on some peaks and what they mark is
    /// not established. For example, ``(descriptor >> 21) & 1`` selects the
    /// lock-mass centroids.
    ///
    /// ``resolution`` / ``noise`` / ``baseline`` / ``signal_to_noise`` are
    /// ``NaN`` and ``descriptor`` is 0 for scans that carry no FT label data
    /// (e.g. ion-trap scans). The profile signal is skipped for speed.
    fn centroid_labels<'py>(
        &self,
        py: Python<'py>,
        scan_number: u32,
    ) -> PyResult<Bound<'py, PyDict>> {
        let pkt = {
            let mut src = self.locked_source()?;
            self.reader
                .read_scan_labels(&mut *src, scan_number)
                .map_err(to_py_err)?
        };

        let n = pkt.peaks.len();
        let has_resolution = pkt.resolutions.len() == n;
        let mut mz = Vec::with_capacity(n);
        let mut intensity = Vec::with_capacity(n);
        let mut resolution = Vec::with_capacity(n);
        let mut noise = Vec::with_capacity(n);
        let mut baseline = Vec::with_capacity(n);
        let mut signal_to_noise = Vec::with_capacity(n);

        for (i, p) in pkt.peaks.iter().enumerate() {
            mz.push(p.mz);
            intensity.push(p.abundance);
            resolution.push(if has_resolution {
                pkt.resolutions[i]
            } else {
                f32::NAN
            });
            match pkt.noise_at(p.mz) {
                Some((nz, bl)) => {
                    noise.push(nz);
                    baseline.push(bl);
                    // S:N = (intensity - baseline) / (noise - baseline).
                    let denom = nz - bl;
                    signal_to_noise.push(if denom > 0.0 {
                        (p.abundance - bl) / denom
                    } else {
                        f32::NAN
                    });
                }
                None => {
                    noise.push(f32::NAN);
                    baseline.push(f32::NAN);
                    signal_to_noise.push(f32::NAN);
                }
            }
        }

        // Zero where the scan stores no descriptor stream, so the array stays
        // aligned with the peak list.
        let descriptor = if pkt.descriptors.len() == n {
            pkt.descriptors
        } else {
            vec![0u32; n]
        };

        let d = PyDict::new(py);
        d.set_item("mz", mz.to_pyarray(py))?;
        d.set_item("intensity", intensity.to_pyarray(py))?;
        d.set_item("resolution", resolution.to_pyarray(py))?;
        d.set_item("noise", noise.to_pyarray(py))?;
        d.set_item("baseline", baseline.to_pyarray(py))?;
        d.set_item("signal_to_noise", signal_to_noise.to_pyarray(py))?;
        d.set_item("descriptor", descriptor.to_pyarray(py))?;
        Ok(d)
    }

    /// Return a dict of per-scan metadata + peak arrays.
    ///
    /// The metadata comes from the same derivation the mzML writer uses, so
    /// values here match what :meth:`to_mzml` writes.
    ///
    /// Keys
    /// ----
    /// scan_number : int
    /// scan_event : int  (scan event index, as stored in the scan index;
    ///     some files store 0xFFFF)
    /// scan_segment : int  (scan segment index, as stored in the scan index;
    ///     some files store 0xFFFF)
    /// data_size : int  (scan data packet size, as stored in the scan index)
    /// ms_level : int
    /// is_dia : bool
    /// is_wideband : bool
    /// polarity : str  ("+" or "-")
    /// scan_mode : str | None  ("centroid" or "profile")
    /// analyzer : str | None  ("FTMS", "ITMS", ...)
    /// retention_time : float  (minutes)
    /// filter_string : str | None
    /// total_ion_current : float
    /// base_peak_mz : float
    /// base_peak_intensity : float
    /// low_mz : float
    /// high_mz : float
    /// ion_injection_time_ms : float | None
    /// faims_cv : float | None  (FAIMS compensation voltage, volts)
    /// charge : int | None
    /// precursor_mz : float | None  (selected precursor: trailer
    ///     monoisotopic m/z, falling back to the isolation target and then to
    ///     the scan event's first reaction)
    /// isolation_target_mz : float | None  (isolation window center)
    /// isolation_width : float | None
    /// collision_energy : float | None
    /// collision_energy_steps : list[float] | None  (every step of a stepped
    ///     collision energy; collision_energy is then their mean. None when
    ///     the scan has a single energy)
    /// collision_energy_unit : str | None  ("nce" or "ev"; None when the
    ///     file does not state the unit of collision_energy)
    /// collision_energy_source : str | None  (where collision_energy was
    ///     read from: "trailer_nce", "trailer_ev", "scan_event" or
    ///     "srm_transition"; when a trailer stores both an NCE and an eV
    ///     value, the NCE value is reported)
    /// collision_energy_is_nce : bool  (True when collision_energy_unit is
    ///     "nce"; False for "ev" and for an unknown unit)
    /// activation : str | None  ("hcd", "cid", "etd", "ethcd")
    /// master_scan_number : int | None  (scan that triggered this one)
    /// extra : dict[str, str]  (every other decoded ``opentfraw.*`` value
    ///     the scan carries; see :func:`extra_field_keys`)
    /// mz : numpy.ndarray[float64]
    /// intensity : numpy.ndarray[float32]
    ///
    /// The precursor keys are None (and collision_energy_is_nce False) for
    /// MS1 scans.
    ///
    /// Emits a ``UserWarning`` for a TSQ Vantage scan whose peak count was
    /// recovered from the scan index or is unverified (see :meth:`peaks`).
    fn scan<'py>(&self, py: Python<'py>, scan_number: u32) -> PyResult<Bound<'py, PyDict>> {
        let first = self.first_scan();
        let idx = scan_number.checked_sub(first).ok_or_else(|| {
            PyIndexError::new_err(format!("scan {scan_number} < first scan {first}"))
        })?;
        let meta = scan_metadata(&self.reader, idx)
            .ok_or_else(|| PyIndexError::new_err(format!("scan {scan_number} out of range")))?;

        let (mz, intensity) = self.peaks(py, scan_number)?;
        let d = metadata_dict(py, &self.reader, &meta)?;
        d.set_item("mz", mz)?;
        d.set_item("intensity", intensity)?;
        Ok(d)
    }

    /// Return the metadata of every scan as columns, without reading any
    /// peak data.
    ///
    /// The result maps each :meth:`scan` key except ``mz`` and ``intensity``
    /// to a list with one entry per scan, in scan order, so
    /// ``pandas.DataFrame(raw.scan_table())`` gives one row per scan. It is
    /// much faster than :meth:`iter_scans` when only metadata is needed.
    fn scan_table<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let columns = PyDict::new(py);
        for idx in 0..self.reader.num_scans {
            let Some(meta) = scan_metadata(&self.reader, idx) else {
                continue;
            };
            for (key, value) in metadata_dict(py, &self.reader, &meta)?.iter() {
                match columns.get_item(&key)? {
                    Some(column) => column.cast_into::<PyList>()?.append(value)?,
                    None => columns.set_item(key, PyList::new(py, [value])?)?,
                }
            }
        }
        Ok(columns)
    }

    /// Return a list with one dict per scan, identical in shape to :meth:`scan`.
    ///
    /// Equivalent to ``[raw.scan(n) for n in range(raw.first_scan, raw.last_scan+1)]``
    /// but avoids Python-level arithmetic in the hot loop. All scans are
    /// decoded eagerly into memory; this is a list, not a lazy iterator.
    /// Like :meth:`scan`, it emits a ``UserWarning`` for a TSQ Vantage scan
    /// whose peak count was recovered or is unverified.
    fn iter_scans<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let first = self.first_scan();
        let n = self.num_scans();
        let list = PyList::empty(py);
        for i in 0..n {
            let d = self.scan(py, first + i)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// Enumerate all controllers in this RAW file as a list of dicts.
    ///
    /// Multi-detector acquisition systems write one controller per detector
    /// (MS, UV, PDA, Analog) alongside the main MS controller; this exposes
    /// each one. Single-controller files (the common case) return a
    /// one-element list.
    ///
    /// Keys
    /// ----
    /// index : int
    /// is_ms_controller : bool
    /// controller_type : str  (``"Ms"`` or ``"Other"``; the kind of a non-MS
    ///     controller is not decoded)
    /// first_scan : int
    /// last_scan : int
    /// start_time : float  (minutes)
    /// end_time : float  (minutes)
    fn controllers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let mut src = self.locked_source()?;
        let infos = self.reader.controllers(&mut *src).map_err(to_py_err)?;

        let list = PyList::empty(py);
        for info in infos {
            let d = PyDict::new(py);
            d.set_item("index", info.index)?;
            d.set_item("is_ms_controller", info.is_ms_controller)?;
            d.set_item("controller_type", format!("{:?}", info.controller_type))?;
            d.set_item("first_scan", info.first_scan)?;
            d.set_item("last_scan", info.last_scan)?;
            d.set_item("start_time", info.start_time)?;
            d.set_item("end_time", info.end_time)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// Best-effort extraction of the embedded acquisition method text.
    ///
    /// Thermo RAW files embed the acquisition method as a UTF-16LE text or
    /// XML blob in the metadata region. Returns `None` if no suitable text
    /// block is found or if no method was embedded in the file, and raises
    /// ``OSError`` if the file cannot be read. This is
    /// distinct from :attr:`sample_info`'s ``inst_method`` field, which is
    /// just the method file name (e.g. ``"Standard_HCD.meth"``) rather than
    /// its embedded contents.
    fn instrument_method_text(&self) -> PyResult<Option<String>> {
        let mut src = self.locked_source()?;
        self.reader
            .instrument_method_text(&mut *src)
            .map_err(to_py_err)
    }

    /// Write the entire file out as mzML 1.1.0 to `out_path`.
    ///
    /// Each spectrum carries the file's ``opentfraw.*`` extra values (see
    /// :func:`extra_field_keys`) as ``<userParam>`` elements. Pass
    /// ``extra_fields`` to write only the listed keys, or
    /// ``exclude_extra_fields`` to write all but the listed keys;
    /// ``extra_fields=[]`` writes none.
    ///
    /// By default a scan whose data cannot be decoded stops the conversion
    /// and raises ``OSError``; the file at ``out_path`` is then incomplete.
    /// With ``skip_unreadable=True`` such scans are left out, the rest are
    /// written, and a ``UserWarning`` states how many were left out. The
    /// ``<spectrumList count>`` attribute still counts the skipped scans.
    ///
    /// The writer also raises ``OSError`` for a scan whose collision energy
    /// has no stated unit, whose precursor references a spectrum that is not
    /// in the output, or whose m/z values are not ascending. ``allow`` lists
    /// the checks to relax (``"unknown_collision_energy_unit"``,
    /// ``"dangling_precursor_ref"``, ``"unknown_scan_mode"``,
    /// ``"spectrum_count_shortfall"``): such a scan is written with a
    /// warning userParam. A ``UserWarning`` states how many scans carry each
    /// warning, including ``empty_spectrum`` for a scan with no
    /// peaks. Unsorted m/z has no check to relax. An unknown name raises
    /// ``ValueError``.
    ///
    /// A TSQ Vantage scan whose default peak count disagrees with the scan
    /// index is read with the one count the index confirms; each such record
    /// has the warning ``opentfraw.peak_count_recovered``. When no single
    /// count agrees, the default peaks carry the warning
    /// ``opentfraw.peak_count_unverified`` and the writer refuses them unless
    /// their m/z is finite and ascending. Both are counted in the
    /// ``UserWarning`` above.
    ///
    /// Returns the number of records left out (always 0 unless
    /// ``skip_unreadable=True``).
    #[pyo3(signature = (out_path, extra_fields=None, exclude_extra_fields=None, skip_unreadable=false, allow=None))]
    fn to_mzml(
        &self,
        py: Python<'_>,
        out_path: &str,
        extra_fields: Option<Vec<String>>,
        exclude_extra_fields: Option<Vec<String>>,
        skip_unreadable: bool,
        allow: Option<Vec<String>>,
    ) -> PyResult<usize> {
        let mut leniency = Leniency::strict();
        for name in allow.unwrap_or_default() {
            let check = name
                .parse::<Check>()
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
            leniency = leniency.with(check);
        }
        let selection = match (extra_fields, exclude_extra_fields) {
            (Some(_), Some(_)) => {
                return Err(PyValueError::new_err(
                    "pass extra_fields or exclude_extra_fields, not both",
                ))
            }
            (Some(keys), None) => {
                check_extra_keys(&keys)?;
                ExtraFields::Only(keys)
            }
            (None, Some(keys)) => {
                check_extra_keys(&keys)?;
                ExtraFields::Except(keys)
            }
            (None, None) => ExtraFields::All,
        };
        let policy = if skip_unreadable {
            RecordErrorPolicy::Skip
        } else {
            RecordErrorPolicy::Fail
        };
        let options = WriteOptions::new()
            .with_record_error_policy(policy)
            .with_leniency(leniency);
        let raw_filename = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| PyValueError::new_err("non-UTF8 file name"))?;
        let out_file = File::create(out_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let mut out = std::io::BufWriter::new(out_file);
        let summary = {
            // Release the source lock before any warning runs Python code.
            let mut src = self.locked_source()?;
            let mut source = OpenTfRawSource::new(&self.reader, &mut *src, raw_filename, false)
                .with_extra_fields(selection);
            openmassspec_core::write_mzml_with_options(&mut source, &mut out, &options)
                .map_err(|e| PyIOError::new_err(e.to_string()))?
        };
        out.flush().map_err(|e| PyIOError::new_err(e.to_string()))?;
        let skipped = summary.skipped();
        if skipped > 0 {
            let message = CString::new(format!(
                "to_mzml left out {skipped} unreadable record(s) from {raw_filename}"
            ))
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
            PyErr::warn(py, &py.get_type::<PyUserWarning>(), &message, 1)?;
        }
        for (code, count) in &summary.warning_counts {
            let message = CString::new(format!(
                "to_mzml wrote {count} record(s) from {raw_filename} with warning {code}"
            ))
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
            PyErr::warn(py, &py.get_type::<PyUserWarning>(), &message, 1)?;
        }
        Ok(skipped)
    }
}

/// Emit a Python `UserWarning` attributed to the caller.
fn warn_user(py: Python<'_>, message: &str) -> PyResult<()> {
    let message = CString::new(message).map_err(|e| PyValueError::new_err(e.to_string()))?;
    PyErr::warn(py, &py.get_type::<PyUserWarning>(), &message, 1)
}

/// The metadata keys of :meth:`RawFile.scan` for one scan (everything but
/// the peak arrays).
fn metadata_dict<'py>(
    py: Python<'py>,
    reader: &RawFileReader,
    meta: &ScanMetadata,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let polarity = match meta.polarity {
        Some(Polarity::Positive) => "+",
        Some(Polarity::Negative) => "-",
        _ => "",
    };
    let scan_mode = meta.scan_mode.map(|m| m.as_str());
    let precursor = meta.precursor.as_ref();

    d.set_item("scan_number", meta.scan_number)?;
    d.set_item("scan_event", meta.scan_event)?;
    d.set_item("scan_segment", meta.scan_segment)?;
    d.set_item("data_size", meta.data_size)?;
    d.set_item("ms_level", meta.ms_level)?;
    d.set_item("is_dia", meta.is_dia)?;
    d.set_item("is_wideband", meta.is_wideband)?;
    d.set_item("polarity", polarity)?;
    d.set_item("scan_mode", scan_mode)?;
    d.set_item("analyzer", meta.analyzer.map(|a| a.as_str()))?;
    d.set_item("retention_time", meta.retention_time_min)?;
    d.set_item("filter_string", &meta.filter)?;
    d.set_item("total_ion_current", meta.total_ion_current)?;
    d.set_item("base_peak_mz", meta.base_peak_mz)?;
    d.set_item("base_peak_intensity", meta.base_peak_intensity)?;
    d.set_item("low_mz", meta.low_mz)?;
    d.set_item("high_mz", meta.high_mz)?;
    d.set_item("ion_injection_time_ms", meta.ion_injection_time_ms)?;
    d.set_item("faims_cv", meta.faims_cv)?;
    d.set_item("charge", precursor.and_then(|p| p.charge))?;
    d.set_item("precursor_mz", precursor.and_then(|p| p.selected_mz))?;
    d.set_item("isolation_target_mz", precursor.and_then(|p| p.target_mz))?;
    d.set_item("isolation_width", precursor.and_then(|p| p.isolation_width))?;
    d.set_item(
        "collision_energy",
        precursor.and_then(|p| p.collision_energy),
    )?;
    d.set_item(
        "collision_energy_steps",
        precursor
            .filter(|p| !p.collision_energy_steps.is_empty())
            .map(|p| p.collision_energy_steps.clone()),
    )?;
    d.set_item(
        "collision_energy_unit",
        precursor.and_then(|p| p.collision_energy_unit.map(|u| u.as_str())),
    )?;
    d.set_item(
        "collision_energy_source",
        precursor.and_then(|p| p.collision_energy_source.map(|s| s.as_str())),
    )?;
    d.set_item(
        "collision_energy_is_nce",
        precursor.is_some_and(|p| p.ce_is_nce),
    )?;
    d.set_item(
        "activation",
        precursor.and_then(|p| p.activation.map(|a| activation_str(p.analyzer, a))),
    )?;
    d.set_item(
        "master_scan_number",
        precursor.and_then(|p| p.master_scan_number),
    )?;
    d.set_item("extra", scan_extras(reader, meta, &ExtraFields::All))?;
    Ok(d)
}

fn check_extra_keys(keys: &[String]) -> PyResult<()> {
    let unknown: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| !extra_field_keys().any(|known| known == *k))
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(PyValueError::new_err(format!(
            "unknown extra field(s): {}; see opentfraw.extra_field_keys()",
            unknown.join(", ")
        )))
    }
}

/// Every ``opentfraw.*`` extra field key, in the order they are written.
///
/// These are the keys of :meth:`RawFile.scan`'s ``extra`` dict and of the
/// per-spectrum ``<userParam>`` elements :meth:`RawFile.to_mzml` writes.
#[pyfunction(name = "extra_field_keys")]
fn py_extra_field_keys() -> Vec<&'static str> {
    extra_field_keys().collect()
}

/// OpenTFRaw - Rust Thermo `.raw` file parser.
#[pymodule]
fn opentfraw(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<RecordIter>()?;
    m.add_class::<RawFile>()?;
    m.add_function(wrap_pyfunction!(py_extra_field_keys, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
