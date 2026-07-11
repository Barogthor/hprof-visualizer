#![no_main]

use std::io::Write;

use libfuzzer_sys::fuzz_target;

/// Derives a handful of `u64` probes from the input: every
/// aligned `id_step`-byte window becomes a candidate object ID
/// *and* an arbitrary offset. `id_step` (4 or 8) is picked by
/// the selector byte so probes exercise both id widths. Capped
/// so the loop stays fast.
fn derive_ids(data: &[u8], id_step: usize) -> Vec<u64> {
    let mut ids = Vec::new();
    for chunk in data.chunks_exact(id_step).take(16) {
        let mut buf = [0u8; 8];
        buf[8 - id_step..].copy_from_slice(chunk);
        ids.push(u64::from_be_bytes(buf));
    }
    if ids.is_empty() {
        ids.push(0);
    }
    ids
}

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    // First byte selects the id width used to derive probes,
    // mirroring `fuzz_string_parsing.rs:12-16`. The written
    // file's own header still governs the parse's id_size; this
    // only widens the object-ID/offset probe coverage.
    let id_step = if data[0] & 1 == 0 { 4 } else { 8 };
    let file_bytes = &data[1..];
    let Ok(mut tmp) = tempfile::NamedTempFile::new() else {
        return;
    };
    if tmp.write_all(file_bytes).is_err() || tmp.flush().is_err() {
        return;
    }
    let Ok(hfile) = hprof_parser::HprofFile::from_path(tmp.path()) else {
        return;
    };
    let ids = derive_ids(file_bytes, id_step);
    for &id in &ids {
        let _ = hfile.find_instance(id);
        let _ = hfile.find_prim_array(id);
        let _ = hfile.find_object_array(id);
        let _ = hfile.find_object_array_meta(id);
        // `id` reused as an arbitrary offset — the audit's point.
        let _ = hfile.read_instance_at_offset(id);
        let _ = hfile.read_prim_array_at_offset(id);
    }
    let _ = hfile.batch_find_instances(&ids);
});
