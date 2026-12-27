"""Public TSQ 8000 Evo v66 pairs from Zenodo 6559101 (see CORPUS.md)."""
import os
from pathlib import Path
import xml.etree.ElementTree as ET

import numpy as np
import opentfraw
import pytest


def test_zenodo_6559101_full_scan_and_timed_srm(tmp_path):
    directory = os.environ.get("OPENTFRAW_TSQ_GC")
    if not directory:
        pytest.skip("set OPENTFRAW_TSQ_GC to the Zenodo directory")
    with pytest.raises(OSError, match="timed SRM"):
        opentfraw.RawFile(str(Path(directory) / "211210 A2.raw"))
    raw = opentfraw.RawFile(str(Path(directory) / "211210 A2_FS.raw"))
    assert raw.num_scans == 2513
    for read_profile in (raw.profile, raw.profile_chunks):
        with pytest.raises(ValueError, match="TSQ 8000 Evo full scan") as error:
            read_profile(raw.first_scan)
        assert "SRM" not in str(error.value)
    assert "Scan #1" in raw.instrument_method_text()
    first = raw.scan(raw.first_scan)
    assert first["ms_level"] == 1
    assert first["precursor_mz"] is None
    assert first["polarity"] == "+"
    assert first["scan_mode"] == "centroid"
    assert first["filter_string"].startswith("+ c EI Full ms [")
    mz, intensity = raw.peaks(raw.first_scan)
    assert mz.size == intensity.size == 296
    assert mz[np.argmax(intensity)] == first["base_peak_mz"]
    assert np.sum(intensity, dtype=np.float64) == first["total_ion_current"]

    path = tmp_path / "full.mzML"
    assert raw.to_mzml(str(path)) == 0
    count = 0
    for _, spectrum in ET.iterparse(path):
        if not spectrum.tag.endswith("}spectrum"):
            continue
        cv = {v.get("accession"): v.get("value") for v in spectrum.findall("{*}cvParam")}
        assert cv["MS:1000511"] == "1"
        assert {"MS:1000130", "MS:1000127"} <= cv.keys()
        assert int(spectrum.get("defaultArrayLength")) > 0
        count += 1
        spectrum.clear()
    assert count == raw.num_scans


def test_zenodo_6559101_saturation_in_scan_and_mzml(tmp_path):
    directory = os.environ.get("OPENTFRAW_TSQ_GC")
    if not directory:
        pytest.skip("set OPENTFRAW_TSQ_GC to the Zenodo directory")
    raw = opentfraw.RawFile(str(Path(directory) / "211210 A5_FS.raw"))
    key = "opentfraw.has_saturated_peaks"
    assert key in opentfraw.extra_field_keys()
    for i in (1933, 1934, 1935, 1936):
        label = "true" if i in (1934, 1935) else "false"
        assert raw.scan(raw.first_scan + i)["extra"][key] == label
    out = tmp_path / "flags.mzML"
    assert raw.to_mzml(str(out), extra_fields=[key]) == 0
    flagged = []
    count = 0
    for _, spectrum in ET.iterparse(out):
        if not spectrum.tag.endswith("}spectrum"):
            continue
        param = spectrum.find(f"{{*}}userParam[@name='{key}']")
        assert param is not None
        assert param.get("value") in ("true", "false")
        if param.get("value") == "true":
            flagged.append(int(spectrum.get("index")))
        count += 1
        spectrum.clear()
    assert count == raw.num_scans
    assert flagged == [1934, 1935]
