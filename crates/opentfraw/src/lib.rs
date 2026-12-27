#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]
mod compound_file;
mod error;
mod gc_v66;
mod instrument_method;
mod reader;
mod types;

pub(crate) mod bytes;
#[cfg(test)]
mod test_util;

pub mod audit_tag;
pub mod device;
pub mod error_log;
pub mod extra;
pub mod generic_data;
pub mod header;
pub mod mzml;
pub mod raw_file_info;
pub mod run_header;
pub mod sample_info;
pub mod scan_data;
pub mod scan_event;
pub mod scan_filter;
pub mod scan_format;
pub mod scan_index;
pub mod seq_row;

pub use device::DeviceFamily;
pub use error::{Error, Result};
pub use extra::ExtraFields;
pub use mzml::{
    extract_spectrum, iter_spectra, scan_metadata, write_indexed_mzml, write_mzml, PrecursorInfo,
    ScanMetadata, SpectrumRecord,
};
pub use reader::{
    ControllerInfo, ControllerType, RawFileReader, ScanParams, StatusLogEntry, StatusLogRecord,
};
pub use scan_data::PeakCountCheck;
pub use scan_format::ScanDataFormat;
pub use types::*;
