//! Mechanical layer kinds ("layer types") and the `LayerKindMapping` table.
//!
//! Altium records a mechanical layer's kind twice: as
//! `LAYER_V8_<n>MECHKIND=<name>` in the library or board parameter block, and
//! in the binary `LayerKindMapping` table of (layer, kind) pairs. Placement
//! goes by the table: a footprint primitive on a layer with a kind lands on
//! the board layer of that kind, anything else on the same-numbered layer. A
//! library whose table leaves out the kinds its parameter block declares
//! therefore drops its assembly outline or centre cross on whatever the board
//! keeps at that layer number.
//!
//! `LayerKindMapping/Data` is `[u32 8]["1.0\0" UTF-16LE][u32 signature]
//! [u32 count][count x (u32 layer, u32 kind)]`. Mechanical 1-16 are listed by
//! their legacy layer number (57-72), higher ones as `0x0400_0000 + n`.

use std::collections::BTreeMap;

/// Altium's layer-kind codes by `MECHKIND` name, as read from the tables and
/// parameter blocks Altium writes. 31-36 have not been seen in a file.
const KINDS: &[(u32, &str)] = &[
    (1, "AssemblyTop"),
    (2, "AssemblyBottom"),
    (3, "AssemblyNotes"),
    (4, "Board"),
    (5, "CoatingTop"),
    (6, "CoatingBottom"),
    (7, "ComponentCenterTop"),
    (8, "ComponentCenterBottom"),
    (9, "ComponentOutlineTop"),
    (10, "ComponentOutlineBottom"),
    (11, "CourtyardTop"),
    (12, "CourtyardBottom"),
    (13, "DesignatorTop"),
    (14, "DesignatorBottom"),
    (15, "Dimensions"),
    (16, "DimensionsTop"),
    (17, "DimensionsBottom"),
    (18, "FabNotes"),
    (19, "GluePointsTop"),
    (20, "GluePointsBottom"),
    (21, "GoldPlatingTop"),
    (22, "GoldPlatingBottom"),
    (23, "ValueTop"),
    (24, "ValueBottom"),
    (25, "VCut"),
    (26, "3DBodyTop"),
    (27, "3DBodyBottom"),
    (28, "RouteToolPath"),
    (29, "Sheet"),
    (30, "BoardShape"),
    (37, "TentingTop"),
    (38, "TentingBottom"),
    (39, "CoveringTop"),
    (40, "CoveringBottom"),
    (41, "PluggingTop"),
    (42, "PluggingBottom"),
    (43, "Filling"),
    (44, "Capping"),
];

const V8_MECH_BASE: u32 = 0x0102_0000;
const TABLE_HIGH_MECH_BASE: u32 = 0x0400_0000;

/// Kind code for a `MECHKIND` name (case-insensitive).
pub fn kind_code(name: &str) -> Option<u32> {
    KINDS
        .iter()
        .find(|(_, n)| n.eq_ignore_ascii_case(name))
        .map(|&(c, _)| c)
}

/// `MECHKIND` name of a kind code.
pub fn kind_name(code: u32) -> Option<&'static str> {
    KINDS.iter().find(|&&(c, _)| c == code).map(|&(_, n)| n)
}

/// Table layer id of mechanical layer `n` (1-based).
pub fn table_layer(mech: u32) -> u32 {
    if mech <= 16 {
        56 + mech
    } else {
        TABLE_HIGH_MECH_BASE + mech
    }
}

/// Mechanical layer number of a table layer id, if it is one.
pub fn mech_of_table_layer(layer: u32) -> Option<u32> {
    match layer {
        57..=72 => Some(layer - 56),
        l if l > TABLE_HIGH_MECH_BASE && l <= TABLE_HIGH_MECH_BASE + 0xFFFF => {
            Some(l - TABLE_HIGH_MECH_BASE)
        }
        _ => None,
    }
}

/// A mechanical layer kind declared in a parameter block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredKind {
    /// Mechanical layer number (1-based).
    pub mech: u32,
    /// The `MECHKIND` value as written.
    pub name: String,
    /// Its code, `None` for a name this crate does not know.
    pub code: Option<u32>,
}

/// The mechanical layer kinds a library or board parameter block declares
/// (`LAYER_V8_<i>LAYERID` naming a mechanical layer and a non-empty
/// `LAYER_V8_<i>MECHKIND`), in `<i>` order.
pub fn declared_kinds<'a>(params: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<DeclaredKind> {
    let mut slots: BTreeMap<u32, (Option<u32>, Option<&'a str>)> = BTreeMap::new();
    for (key, value) in params {
        let upper = key.to_ascii_uppercase();
        let Some(rest) = upper.strip_prefix("LAYER_V8_") else {
            continue;
        };
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(index) = rest[..digits].parse::<u32>() else {
            continue;
        };
        let slot = slots.entry(index).or_default();
        match &rest[digits..] {
            "LAYERID" => slot.0 = value.trim().parse().ok(),
            "MECHKIND" => slot.1 = Some(value.trim()),
            _ => {}
        }
    }
    slots
        .into_values()
        .filter_map(|(id, kind)| {
            let mech = id?.checked_sub(V8_MECH_BASE).filter(|m| (1..=0xFFFF).contains(m))?;
            let name = kind.filter(|k| !k.is_empty())?;
            Some(DeclaredKind {
                mech,
                name: name.to_string(),
                code: kind_code(name),
            })
        })
        .collect()
}

/// The table entries for a parameter block's declared kinds (unknown names
/// are left out).
pub fn entries_from_parameters<'a>(
    params: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(u32, u32)> {
    declared_kinds(params)
        .into_iter()
        .filter_map(|d| Some((table_layer(d.mech), d.code?)))
        .collect()
}

/// The signature Altium stores in front of the table: MurmurHash2-32 (seed
/// `0xDEADBEEF`) over 5 bytes per entry (the layer id and the low byte of
/// the kind), taken as 32-bit words with the last one zero-filled and no
/// tail step. Altium fills that last word from whatever follows its buffer,
/// so a stored value only reproduces when the entry count is a multiple of
/// 4; Altium does not check it on load. 0 for an empty table.
pub fn signature(entries: &[(u32, u32)]) -> u32 {
    const M: u32 = 0x5bd1_e995;
    if entries.is_empty() {
        return 0;
    }
    let mut buf = Vec::with_capacity(entries.len() * 5 + 3);
    for &(layer, kind) in entries {
        buf.extend_from_slice(&layer.to_le_bytes());
        buf.push(kind as u8);
    }
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
    let mut h: u32 = 0xdead_beef;
    for word in buf.chunks_exact(4) {
        let mut k = u32::from_le_bytes(word.try_into().unwrap());
        k = k.wrapping_mul(M);
        k ^= k >> 24;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M) ^ k;
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
}

/// Encode a `LayerKindMapping/Data` stream.
pub fn encode(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + entries.len() * 8);
    out.extend_from_slice(&8u32.to_le_bytes());
    for unit in "1.0\0".encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&signature(entries).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for &(layer, kind) in entries {
        out.extend_from_slice(&layer.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
    }
    out
}

/// The entries of a `LayerKindMapping/Data` stream, `None` when it does not
/// parse.
pub fn decode(data: &[u8]) -> Option<Vec<(u32, u32)>> {
    let u32_at = |p: usize| Some(u32::from_le_bytes(data.get(p..p + 4)?.try_into().ok()?));
    let mut p = 4 + u32_at(0)? as usize;
    let count = u32_at(p + 4)? as usize;
    p += 8;
    if data.len() < p + count * 8 {
        return None;
    }
    (0..count)
        .map(|i| Some((u32_at(p + 8 * i)?, u32_at(p + 8 * i + 4)?)))
        .collect()
}

/// The `LayerKindMapping/Data` to write for `entries`: `carried` unchanged
/// when it already lists exactly these entries (Altium's own order and
/// signature survive a round trip), otherwise a fresh table.
pub fn mapping_stream(entries: &[(u32, u32)], carried: Option<&[u8]>) -> Vec<u8> {
    let sorted = |v: &[(u32, u32)]| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    };
    match carried {
        Some(bytes) if decode(bytes).is_some_and(|c| sorted(&c) == sorted(entries)) => {
            bytes.to_vec()
        }
        _ => encode(entries),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 12-entry table as Altium writes it into a board.
    const ALTIUM_TABLE: &str = "0800000031002e0030000000f41cb3360c000000\
        480000000c00000014000004020000001800000408000000460000001b000000\
        3b0000000b000000440000000a0000003c000000070000003a0000001a000000\
        3d000000010000003f0000002b000000400000002c0000004300000009000000";

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn altium_table_decodes_and_reencodes_byte_exact() {
        let bytes = hex(ALTIUM_TABLE);
        let entries = decode(&bytes).unwrap();
        assert_eq!(entries.len(), 12);
        assert_eq!(entries[1], (0x0400_0014, 2)); // Mechanical 20 AssemblyBottom
        assert_eq!(entries[9], (63, 43)); // Mechanical 7 Filling
        assert_eq!(entries[10], (64, 44)); // Mechanical 8 Capping
        assert_eq!(signature(&entries), 0x36b3_1cf4);
        assert_eq!(encode(&entries), bytes);
    }

    #[test]
    fn empty_table_is_altiums_stub() {
        assert_eq!(encode(&[]), hex("0800000031002e00300000000000000000000000"));
        assert_eq!(decode(&encode(&[])), Some(vec![]));
    }

    #[test]
    fn declared_kinds_follow_the_v8_layer_block() {
        let params = [
            ("LAYER_V8_4NAME", "Top Designator"),
            ("LAYER_V8_4LAYERID", "16908292"),
            ("LAYER_V8_4MECHKIND", "DesignatorTop"),
            ("LAYER_V8_7LAYERID", "16908295"),
            ("LAYER_V8_7MECHKIND", "AssemblyTop"),
            ("LAYER_V8_8LAYERID", "16908289"),
            ("LAYER_V8_8MECHKIND", ""),
            ("LAYER_V8_20LAYERID", "16908308"),
            ("LAYER_V8_20MECHKIND", "AssemblyBottom"),
            ("LAYER_V8_21LAYERID", "16973830"),
            ("LAYER_V8_21MECHKIND", "AssemblyTop"),
            ("LAYER_V8_22LAYERID", "16908310"),
            ("LAYER_V8_22MECHKIND", "SomethingNew"),
        ];
        let entries = entries_from_parameters(params);
        assert_eq!(entries, vec![(60, 13), (63, 1), (0x0400_0014, 2)]);
        let declared = declared_kinds(params);
        assert_eq!(declared.last().unwrap().mech, 22);
        assert_eq!(declared.last().unwrap().code, None);
        assert_eq!(mech_of_table_layer(0x0400_0014), Some(20));
        assert_eq!(mech_of_table_layer(63), Some(7));
        assert_eq!(kind_name(26), Some("3DBodyTop"));
    }

    #[test]
    fn mapping_stream_keeps_a_matching_table_and_rebuilds_a_stale_one() {
        let altium = hex(ALTIUM_TABLE);
        let mut entries = decode(&altium).unwrap();
        entries.reverse();
        assert_eq!(mapping_stream(&entries, Some(&altium)), altium);
        let stub = encode(&[]);
        let rebuilt = mapping_stream(&entries, Some(&stub));
        assert_eq!(decode(&rebuilt).unwrap(), entries);
        assert_eq!(mapping_stream(&[], Some(&stub)), stub);
    }
}
