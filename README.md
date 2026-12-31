# OpenTFRaw

[![CI](https://github.com/Sigilweaver/OpenTFRaw/actions/workflows/ci.yml/badge.svg)](https://github.com/Sigilweaver/OpenTFRaw/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.20470600.svg)](https://doi.org/10.5281/zenodo.20470600)
[![crates.io](https://img.shields.io/crates/v/opentfraw.svg)](https://crates.io/crates/opentfraw)
[![PyPI](https://img.shields.io/pypi/v/opentfraw.svg)](https://pypi.org/project/opentfraw/)
[![docs.rs](https://img.shields.io/docsrs/opentfraw)](https://docs.rs/opentfraw)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/Sigilweaver/OpenTFRaw/blob/main/LICENSE)
[![Rust MSRV](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://www.rust-lang.org)

> Part of the [OpenMassSpec](https://github.com/Sigilweaver/OpenMassSpec)
> stack for mass spectrometry raw-file access.

Rust and Python reader for Thermo Fisher `.raw` mass spectrometry files.
It is tested on format versions 63, 64 and 66, from LTQ ion traps through
Orbitrap Astral and TSQ Altis (see [CORPUS.md](https://github.com/Sigilweaver/OpenTFRaw/blob/main/CORPUS.md)).

If OpenTFRaw is useful to you, starring the repo helps other people find it.

Documentation: [sigilweaver.app/opentfraw/docs](https://sigilweaver.app/opentfraw/docs)

## Status

OpenTFRaw is usable today and in active development, but it is not yet fully
stable. Major versions may still change the API, and some instruments and
acquisition modes are incomplete. Pin a version, and check results against
the vendor's software before relying on them.

**Most important known issue:** scan metadata such as MS level, polarity and
precursor is wrong on 34 of the 291 files in our public test corpus (12%),
mostly from Orbitrap Fusion Lumos. Precursor m/z also reads as 0.5 on 4
other Fusion Lumos files. Peak m/z and intensity are not affected by the
misread metadata.

Everything known to be wrong, missing or untested is in
[**Known issues and gaps**](https://github.com/Sigilweaver/OpenTFRaw/blob/main/KNOWN_ISSUES.md).

## Install

**Prefer [`openmassspec-io`](https://github.com/Sigilweaver/OpenMassSpec)
with the `thermo` feature/extra** unless you need this parser standalone
(minimal dependencies, or building your own abstraction) - the umbrella
gives you format auto-detection, mzML conversion, and Arrow streaming
across all wired-in vendors for free:

```sh
cargo add openmassspec-io --features thermo
```

```sh
pip install openmassspec[thermo]
```

Standalone:

Rust:

```sh
cargo add opentfraw
```

Python:

```sh
pip install opentfraw
```

## Quickstart

Rust:

```rust
use std::{fs::File, io::BufReader};
use opentfraw::RawFileReader;

let raw = RawFileReader::open_path("sample.raw")?;
// Buffer the scan reads: an unbuffered File is about 11x slower.
let mut file = BufReader::new(File::open("sample.raw")?);
let info = &raw.run_header.sample_info;
for scan_num in info.first_scan_number..=info.last_scan_number {
    let peaks = raw.read_scan_peaks(&mut file, scan_num)?;
    println!("scan {scan_num}: {} peaks", peaks.len());
}
```

Python:

```python
import opentfraw

raw = opentfraw.RawFile("run.raw")
mz, intensity = raw.peaks(3)
print(raw.scan(3)["filter_string"])
raw.to_mzml("run.mzML")
```

See the [docs site](https://sigilweaver.app/opentfraw/docs) for the full
guide, format specification, and API reference.

## Used by

| Project | Description |
|---------|-------------|
| [Mascope](https://github.com/ultra-trace-systems/mascope) by [Ultra Trace](https://github.com/ultra-trace-systems) | Mass spectrometry data analysis platform using OpenTFRaw to ingest Thermo `.raw` files. |

## License

Apache-2.0. See [LICENSE](https://github.com/Sigilweaver/OpenTFRaw/blob/main/LICENSE).

The format specification was developed by binary analysis of public
mass-spectrometry datasets (PRIDE accessions). See
[CORPUS.md](https://github.com/Sigilweaver/OpenTFRaw/blob/main/CORPUS.md) and [ATTRIBUTION.md](https://github.com/Sigilweaver/OpenTFRaw/blob/main/ATTRIBUTION.md).
