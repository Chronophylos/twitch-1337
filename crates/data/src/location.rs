//! Packed table of lookup airports.
//!
//! Build emits a flat little-endian blob (`include_bytes!`) so PIE reloc tables
//! stay tiny — unlike `&str`-heavy generated Rust structs.

use std::str;
use std::sync::OnceLock;

/// One lookup airport decoded from the packed blob.
///
/// String fields borrow into the static blob (runtime slices), not into a
/// reloc-heavy static struct table.
#[derive(Debug, Clone, Copy)]
pub struct LookupAirport {
    pub icao: Option<&'static str>,
    pub iata: Option<&'static str>,
    pub name: &'static str,
    pub lat: f32,
    pub lon: f32,
}

const LOOKUP_MAGIC: &[u8; 4] = b"LKA1";
const LOOKUP_HEADER_LEN: usize = 12;
const LOOKUP_ROW_SIZE: usize = 24;
const LOOKUP_FLAG_ICAO: u8 = 1;
const LOOKUP_FLAG_IATA: u8 = 2;

static LOOKUP_AIRPORT_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/location_airports.bin"));

#[expect(
    clippy::expect_used,
    reason = "slice is exactly 4 bytes by construction (off..off + 4)"
)]
fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().expect("u32 slice"))
}

#[expect(
    clippy::expect_used,
    reason = "slice is exactly 4 bytes by construction (off..off + 4)"
)]
fn read_f32_le(bytes: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(bytes[off..off + 4].try_into().expect("f32 slice"))
}

struct LookupMeta {
    count: usize,
    rows_end: usize,
}

fn lookup_meta() -> &'static LookupMeta {
    static META: OnceLock<LookupMeta> = OnceLock::new();
    META.get_or_init(|| {
        assert!(
            LOOKUP_AIRPORT_BLOB.len() >= LOOKUP_HEADER_LEN,
            "lookup airport blob too short"
        );
        assert_eq!(
            &LOOKUP_AIRPORT_BLOB[..4],
            LOOKUP_MAGIC.as_slice(),
            "lookup airport blob magic mismatch"
        );
        let count = read_u32_le(LOOKUP_AIRPORT_BLOB, 4) as usize;
        let name_blob_len = read_u32_le(LOOKUP_AIRPORT_BLOB, 8) as usize;
        let rows_end = LOOKUP_HEADER_LEN + count * LOOKUP_ROW_SIZE;
        assert_eq!(
            LOOKUP_AIRPORT_BLOB.len(),
            rows_end + name_blob_len,
            "lookup airport blob length mismatch"
        );
        LookupMeta { count, rows_end }
    })
}

#[expect(
    clippy::expect_used,
    reason = "build.rs writes ICAO/IATA codes and names into the baked blob as validated UTF-8"
)]
fn decode_lookup_airport(index: usize) -> LookupAirport {
    let meta = lookup_meta();
    assert!(index < meta.count, "lookup airport index out of range");
    let row_off = LOOKUP_HEADER_LEN + index * LOOKUP_ROW_SIZE;
    let row = &LOOKUP_AIRPORT_BLOB[row_off..row_off + LOOKUP_ROW_SIZE];
    let flags = row[7];
    let lat = read_f32_le(row, 8);
    let lon = read_f32_le(row, 12);
    let name_off = read_u32_le(row, 16) as usize;
    let name_len = read_u32_le(row, 20) as usize;
    let name_bytes =
        &LOOKUP_AIRPORT_BLOB[meta.rows_end + name_off..meta.rows_end + name_off + name_len];
    let name = str::from_utf8(name_bytes).expect("airport name utf8");

    let icao = if flags & LOOKUP_FLAG_ICAO != 0 {
        Some(str::from_utf8(&row[0..4]).expect("icao utf8"))
    } else {
        None
    };
    let iata = if flags & LOOKUP_FLAG_IATA != 0 {
        Some(str::from_utf8(&row[4..7]).expect("iata utf8"))
    } else {
        None
    };

    LookupAirport {
        icao,
        iata,
        name,
        lat,
        lon,
    }
}

/// Number of packed lookup airports.
pub fn lookup_airport_count() -> usize {
    lookup_meta().count
}

/// Decode the lookup airport at `index` (0..count).
pub fn lookup_airport_at(index: usize) -> LookupAirport {
    decode_lookup_airport(index)
}

/// Iterate all packed lookup airports.
pub fn lookup_airports() -> impl Iterator<Item = LookupAirport> {
    (0..lookup_airport_count()).map(lookup_airport_at)
}

pub fn lookup_by_icao(code: &str) -> Option<LookupAirport> {
    lookup_airports().find(|a| a.icao.is_some_and(|c| c.eq_ignore_ascii_case(code)))
}

pub fn lookup_by_iata(code: &str) -> Option<LookupAirport> {
    lookup_airports().find(|a| a.iata.is_some_and(|c| c.eq_ignore_ascii_case(code)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eddf_and_fra_resolve() {
        let by_icao = lookup_by_icao("EDDF").expect("EDDF");
        assert!(by_icao.name.to_ascii_lowercase().contains("frankfurt"));
        assert!((by_icao.lat - 50.03).abs() < 0.1);
        let by_iata = lookup_by_iata("FRA").expect("FRA");
        assert_eq!(by_iata.icao, Some("EDDF"));
    }

    #[test]
    fn packed_blob_is_dense() {
        // Informal floor from #388: usable airports alone ~1.8 MiB packed.
        assert!(
            LOOKUP_AIRPORT_BLOB.len() < 2_500_000,
            "{}",
            LOOKUP_AIRPORT_BLOB.len()
        );
        assert!(lookup_airport_count() > 30_000);
    }
}
