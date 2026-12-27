---
sidebar_position: 2
---

# Scan data

Scan peak data is laid out one of four ways. `RawFileReader::open`
inspects the file version and first scan to pick a decoder, stored as
`scan_format: ScanDataFormat`.

| Variant        | When it applies                              | Instruments              |
| -------------- | -------------------------------------------- | ------------------------ |
| `PacketHeader` | Profile + centroid scans with a header packet| Orbitrap, ion trap       |
| `FlatV63`      | Variable-size flat peaks, version `<= 63`    | Older TSQ / SRM          |
| `FlatV66`      | Fixed 12-byte peak triplets, version `>= 64` | TSQ Quantiva, Altis SRM  |
| `GcV66`        | Centroid pairs with a 56-byte footer, version 66 | TSQ 8000 Evo full scans |

TSQ 8000 Evo support covers positive EI centroid Q1 or Q3 full scans. Timed
SRM and other methods without scan events return an unsupported error when
the file is opened.

`read_scan_peaks(file, scan_num)` returns:

```rust
pub struct ScanPeaks {
    pub mz: Vec<f64>,
    pub intensity: Vec<f32>,
}
```

For full layouts of each packet variant see
[Scan index and data](../format/scan-index-and-data).
