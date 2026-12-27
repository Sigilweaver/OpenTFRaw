# Credits

## Prior art

### unfinnigan

Gene Selkov, 2010-2012. Perl and Python reverse-engineering of the Thermo RAW binary format.
The most thorough prior independent analysis of the format, covering versions 57, 62, 63, 64,
and 66. Field names and layout notes from unfinnigan were cross-referenced when validating
field offsets.

Source: https://github.com/prvst/unfinnigan

## Standards

The mzML output follows the [HUPO-PSI mzML 1.1.0 specification](https://www.psidev.info/mzML)
and uses CV terms from the PSI-MS ontology (psi-ms.obo):

    Deutsch EW et al. "A guided tour of the Trans-Proteomic Pipeline."
    Proteomics. 2010;10(6):1150-9. doi:10.1002/pmic.200900375

Instrument CV accessions were cross-referenced against the PSI-MS ontology instrument
model branch (MS:1000031).

The embedded method file is read as a Compound File Binary container, following Microsoft's
open specification [MS-CFB](https://learn.microsoft.com/openspecs/windows_protocols/ms-cfb/)
("Compound File Binary File Format"). Stream reads were checked during development against
[olefile](https://github.com/decalage2/olefile) 0.47 (Philippe Lagadec, BSD-2-Clause), an
independent open-source reader of that format. It is not a dependency.

## Validation corpus

Corpus files were downloaded from the [PRIDE Archive](https://www.ebi.ac.uk/pride/):

    Perez-Riverol Y et al. "The PRIDE database and related tools and resources in 2019:
    improving support for quantification data." Nucleic Acids Res. 2019;47(D1):D442-D450.
    doi:10.1093/nar/gky1106

## Cross-checks against vendor software

The FlatV66 shared-product transition regression uses the public PRIDE
PXD041995 `milla010603.raw` file (TSQ Altis), already listed in
`scripts/sources.json`. SHA-256:
`547ef679e21d727e967ac13be54594de136bfbc0d6634eae468ebb05fe1a3aa0`.
Its bytes independently associate event 6 with Q1 306.707 and Q3 high
513.340509 at record offset 1158030, and event 31 with Q1 365.216 and
Q3 high 587.352137 at record offset 1254845. Offsets are decimal bytes
from the file start; each record has the u32 event ID, Q1 at +8, Q3 low
at +16, and Q3 high at +24. PR #80 additionally disclosed the
contributor's Thermo FreeStyle comparison for these precursor values;
the follow-up validation used only the public file bytes.

The format layouts in this reader come from public data files and the
sources listed above. Contributors have also compared some decoded values
against output from Thermo software they were licensed to run, as a
cross-check under the suite
[format provenance policy](https://github.com/Sigilweaver/ops/blob/main/PROVENANCE.md).
Values cross-checked this way:

- Per-peak centroid label data: resolution, noise, baseline, and the
  derived signal-to-noise ratio (Orbitrap Exploris 120 and Q Exactive Plus
  files).
- Orbitrap Exploris scan events: the m/z conversion coefficients used for
  profile m/z, and the MS2 precursor m/z and activation energy.
- Per-scan trailer parameter labels and values, such as the calibrated HCD
  energy.
- Scan filter strings, including the two-clause EThcD form on tribrid
  instruments.
- Which collision energy is reported when a scan carries both a normalized
  and an eV value.
- Per-centroid descriptor words: the lock-mass bit (Q Exactive Plus files).

The TSQ 8000 Evo method sections in [CORPUS.md](CORPUS.md) can be read
from the public [Zenodo 6559101 files](https://doi.org/10.5281/zenodo.6559101).
A separate downstream application compared the mass range, ionization,
polarity, centroid mode and scan duration with Thermo RawFileReader 8.0.6
on nine private TSQ 8000 Evo and two ISQ 7610 full-scan files.

On the same files, the downstream application also compared peak arrays,
retention times and per-scan saturation flags with RawFileReader. Earlier comparisons used
[ThermoRawFileParser](https://github.com/CompOmics/ThermoRawFileParser),
which reads files through Thermo's libraries, to check representative TSQ
spectra and retention times across five sample groups and peak arrays from
101 scans per ISQ file. OpenTFRaw does not decode ISQ 7610 files. The TSQ
decoder tests use the public scan index and record boundaries as
independent checks.

The RawFileReader comparison also covered the saturation flag for each
scan. The public descriptor and flag bytes described in CORPUS.md supply
the expected values for the OpenTFRaw tests.

## Rust dependencies

- [roxmltree](https://github.com/RazrFalcon/roxmltree) -- read-only parsing of
  embedded method XML (Yevhenii Reizner, MIT/Apache-2.0).

- [thiserror](https://github.com/dtolnay/thiserror) -- derive macro for Error impls (David Tolnay, MIT/Apache-2.0)
- [pyo3](https://github.com/PyO3/pyo3) -- Rust/Python bindings (PyO3 contributors, MIT/Apache-2.0)
- [numpy](https://github.com/PyO3/rust-numpy) -- PyO3 numpy integration (PyO3 contributors, BSD-2-Clause)
- [maturin](https://github.com/PyO3/maturin) -- Python wheel build tool (PyO3 contributors, MIT/Apache-2.0)
