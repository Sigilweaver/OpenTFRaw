# Scan Parameters (Generic Records)

_ScanParameters, GenericDataHeader/Descriptor/Record_

## 25. ScanParameters

Per-scan metadata (also called "trailer extra" in Thermo parlance). Located at
`RunHeader.scan_params_addr`.

This stream is **self-describing**: a GenericDataHeader defines the field
layout, followed by one GenericRecord per scan. The GenericDataHeader is NOT
stored at `scan_params_addr` itself; it is located somewhere between
`RunHeader.error_log_addr` and `RunHeader.scan_trailer_addr` in the file,
after the error-log entries (the instrument log ends at `error_log_addr`).
It is found by scanning forward from
`error_log_addr` looking for a valid GDH whose `fixed_record_size()` matches
`(file_size − scan_params_addr) / num_scans`.

### 25.1 Stream Layout at `scan_params_addr`

Records begin **directly** at `scan_params_addr` - there is no preamble u32 or
any other header at this offset. The file may contain a few trailing bytes
(typically 4-8) after the last record; these are not part of any scan.

| Byte offset | Description |
|-------------|-------------|
| 0 | First byte of Record[0] (first scan) |
| record_size | First byte of Record[1] |
| ... | ... |
| (num_scans − 1) × record_size | First byte of Record[num_scans − 1] |
| num_scans × record_size | Optional trailing bytes (instrument-dependent) |

### 25.2 Locating the GenericDataHeader

The GDH for the ScanParameters stream is stored in the region bounded by
`RunHeader.error_log_addr` (inclusive) and `RunHeader.scan_trailer_addr`
(exclusive). Because the error log and the ScanParameters GDH share this
region, the reader locates the GDH by linear forward
scan:

1. Compute `expected_record_size = (file_size − scan_params_addr) / num_scans`
   (integer division).
2. Scan from `error_log_addr` toward `scan_trailer_addr`, attempting to decode
   a GenericDataHeader at each plausible alignment.
3. Accept the first GDH whose `fixed_record_size()` equals `expected_record_size`
   (first pass). If no exact match is found, accept any structurally valid GDH
   (second pass).

TSQ 8000 Evo full-scan files have a schema with one field, too small for this
search. The reader accepts it only as an exact, unique match for the
`"Scan Has Saturated Peaks:"` Bool descriptor.

### 25.3 Common Fields

The exact field set and order vary by instrument family and firmware version.
Representative fields:

| Label | Type | Description |
|-------|------|-------------|
| `"Ion Injection Time (ms):"` | Float32 or Float64 | Fill time in ms |
| `"Charge State:"` | Int32 | Precursor charge (0 = MS1 / unknown) |
| `"Monoisotopic M/Z:"` | Float64 | Monoisotopic precursor m/z (0 = not determined) |
| `"Master Scan Number:"` | Int32 | Parent MS1 scan number (−1 = none) |
| `"Master Index:"` | Int32 | Alternative master scan reference (newer firmware) |
| `"Micro Scan Count:"` | Int32 | Number of micro-scans averaged |
| `"Scan Segment:"` | Int32 | Segment index |
| `"Scan Event:"` | Int32 | Event index within segment |
| `"Orbitrap Resolution:"` | Int32 | Resolving power (older firmware) |
| `"FT Resolution:"` | Int32 | Resolving power (newer firmware) |
| `"HCD Energy:"` | AsciiString | Collision energy (may be stepped, e.g. `"27 30 33"`) |
| `"Elapsed Scan Time (sec):"` | Float32 or Float64 | Scan duration |
| `"AGC:"` | Bool or AsciiString | AGC on/off (`"On "` / `"Off"`) |
| `"AGC Target:"` | Int32 | Target ion count |
| `"Max. Ion Time (ms):"` | Float64 | Maximum allowed fill time |
| `"Number of LM Found:"` | Int32 | Number of lock masses matched |
| `"LM Correction (ppm):"` | Float64 | Applied lock-mass correction |
| `"Scan Has Saturated Peaks:"` | Bool | Whether any peak in the scan saturated (TSQ 8000 Evo) |

Older LTQ Orbitrap instruments prepend one or more empty-label `AsciiString`
fields (containing `\t`-separated internal state) before the human-readable
fields above.

### 25.4 Activation Energy

Activation energy is read from these scan-parameter labels:

| Label | Kind | Form |
|-------|------|------|
| `"HCD Energy:"` | NCE | String, optional trailing `%` |
| `"HCD Energy V:"` | NCE | String, optional trailing `%` |
| `"HCD Energy eV:"` | eV | Numeric |

Each label states its unit. A stepped scan stores every step in one string,
separated by commas or spaces (`"29.10,30.00,30.90"`, `"27 30 33"`); the
reader then reports every step with the label's unit, and the mean of the
steps as the single value. A label that lists one value is read as that
value. When a scan carries both an NCE label and an eV label, OpenTFRaw
reports the NCE value; this priority is a project choice. The eV label is
used only when no NCE label is present. The reader's
`activation_energy_is_nce` (Python: `collision_energy_is_nce`) says which kind
was reported. A value of zero is treated as not set. A label that holds text
(`"N/A"`, empty) yields no value.

When no label gives a value, the reader takes the energy of the scan event's
first reaction. The scan event stores a bare number. Its unit is the one the
embedded instrument method states: `Normalized Coll. Energy: 35.0` (LTQ,
Velos, Elite and FT families), `Collision Energy (%) = 32` (Fusion family) or
`EnergyType="normalized"` on the `Fragmentation_*` element (Q Exactive
family). With no such statement, or a conflicting one, the unit is unknown.
SRM collision energies come from the transition table and are electronvolts.

---

## 26. GenericDataHeader

Self-describing header that defines the schema for GenericRecord streams.

| Order | Type | Field | Description |
|-------|------|-------|-------------|
| 1 | UInt32 | n | Number of field descriptors |
| 2 | GenericDataDescriptor[n] | fields | Array of field descriptors |

After decoding, the header produces a **template list** used to decode each
subsequent GenericRecord.

---

## 27. GenericDataDescriptor

A single field descriptor within a GenericDataHeader.

| Order | Type | Field | Description |
|-------|------|-------|-------------|
| 1 | UInt32 | type | Data type code (see table below) |
| 2 | UInt32 | length | Byte length (for string types) |
| 3 | PascalStringWin32 | label | Human-readable field name |

### 27.1 Type Codes

| Code | Type | Size | Description |
|------|------|------|-------------|
| 0x0 | - | 0 | Gap/section separator (no data) |
| 0x1 | Int8 | 1 | Signed byte |
| 0x2 | UInt8 | 1 | Boolean (true/false) |
| 0x3 | UInt8 | 1 | Boolean (yes/no) |
| 0x4 | UInt8 | 1 | Boolean (on/off) |
| 0x5 | UInt8 | 1 | Unsigned byte |
| 0x6 | Int16 | 2 | Signed short |
| 0x7 | UInt16 | 2 | Unsigned short |
| 0x8 | Int32 | 4 | Signed long |
| 0x9 | UInt32 | 4 | Unsigned long |
| 0xA | Float32 | 4 | Single-precision float |
| 0xB | Float64 | 8 | Double-precision float |
| 0xC | String | `length` | ASCIIZ string |
| 0xD | WString | `length × 2` | UTF-16-LE null-terminated string |

---

## 28. GenericRecord

A single data record decoded using the templates generated by a
GenericDataHeader. The fields are read sequentially in the order defined by the
header's descriptor array.

Each field's type and size are determined by the corresponding
GenericDataDescriptor. Type 0x0 (gap) produces no data - it is a label-only
separator.

---

