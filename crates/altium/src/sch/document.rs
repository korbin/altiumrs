//! Schematic document (`.SchDoc`).

use std::collections::BTreeMap;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use super::component::Component;
use super::primitives::{
    Arc, Bezier, Blanket, Bus, BusEntry, Ellipse, EllipticalArc, HarnessConnector, Image, Junction,
    Label, Line, NetLabel, NoErc, Parameter, ParameterSet, Pie, Polygon, Polyline, Port, PowerObject,
    Rectangle, RoundedRectangle, SheetEntry, SheetSymbol, SignalHarness, Symbol, TextFrame, Wire,
};
use crate::coord::{Coord, CoordPoint, CoordRect};
use crate::diagnostic::Diagnostic;

/// A schematic document.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Document {
    pub diagnostics: Vec<Diagnostic>,

    pub components: Vec<Component>,
    pub wires: Vec<Wire>,
    pub net_labels: Vec<NetLabel>,
    pub junctions: Vec<Junction>,
    pub power_objects: Vec<PowerObject>,
    pub labels: Vec<Label>,
    pub parameters: Vec<Parameter>,
    pub lines: Vec<Line>,
    pub rectangles: Vec<Rectangle>,
    pub rounded_rectangles: Vec<RoundedRectangle>,
    pub polygons: Vec<Polygon>,
    pub polylines: Vec<Polyline>,
    pub arcs: Vec<Arc>,
    pub beziers: Vec<Bezier>,
    pub ellipses: Vec<Ellipse>,
    pub elliptical_arcs: Vec<EllipticalArc>,
    pub pies: Vec<Pie>,
    pub text_frames: Vec<TextFrame>,
    pub images: Vec<Image>,
    pub symbols: Vec<Symbol>,
    pub no_ercs: Vec<NoErc>,
    pub bus_entries: Vec<BusEntry>,
    pub buses: Vec<Bus>,
    pub ports: Vec<Port>,
    pub sheet_symbols: Vec<SheetSymbol>,
    pub sheet_entries: Vec<SheetEntry>,
    pub blankets: Vec<Blanket>,
    pub parameter_sets: Vec<ParameterSet>,
    /// Harness connectors (RECORD=215) with their entries (216) and type
    /// label (217) attached.
    #[cfg_attr(feature = "serde", serde(default))]
    pub harness_connectors: Vec<HarnessConnector>,
    /// Signal harness polylines (RECORD=218).
    #[cfg_attr(feature = "serde", serde(default))]
    pub signal_harnesses: Vec<SignalHarness>,

    /// Header parameters (page size, fonts, grid, etc.).
    pub header_parameters: Option<BTreeMap<String, String>>,
    /// Header block of the `Additional` stream, which carries harness
    /// connectors / signal harnesses; `Weight` there is the record count.
    #[cfg_attr(feature = "serde", serde(default))]
    pub additional_header_parameters: Option<BTreeMap<String, String>>,
    /// Sheet settings record (RECORD=31) preserved verbatim.
    pub sheet_settings: Option<BTreeMap<String, String>>,
    /// Template-file reference (RECORD=39): pre-component sheet-level record.
    pub template_record: Option<BTreeMap<String, String>>,
    /// Sheet-level annotations (RECORD=32, e.g. SheetName labels) keyed by
    /// `OWNERINDEX` to a [`super::primitives::SheetSymbol`].
    pub sheet_name_annotations: Vec<BTreeMap<String, String>>,
    /// Sheet-level annotations (RECORD=33, e.g. SheetFileName labels).
    pub sheet_filename_annotations: Vec<BTreeMap<String, String>>,
    /// Raw records that don't map to a known type. Held in the order the
    /// reader encountered them so writes can replay them in position.
    pub raw_records: Vec<super::component::RawRecord>,
    /// Storages/streams we don't model.
    #[cfg_attr(feature = "serde", serde(default, with = "crate::serde_bytes::b64_map"))]
    pub additional_streams: BTreeMap<String, Vec<u8>>,
    /// Records we couldn't classify; kept so writes stay byte-for-byte close.
    pub opaque_records: Vec<BTreeMap<String, String>>,
}

impl Document {
    pub fn bounds(&self) -> CoordRect {
        let mut acc = CoordRect::EMPTY;
        for comp in &self.components {
            acc = acc.union(comp.bounds());
        }
        for r in &self.rectangles {
            acc = acc.union(CoordRect::from_corners(r.corner1, r.corner2));
        }
        for r in &self.rounded_rectangles {
            acc = acc.union(CoordRect::from_corners(r.corner1, r.corner2));
        }
        for line in &self.lines {
            acc = acc.union(CoordRect::from_corners(line.start, line.end));
        }
        for w in &self.wires {
            for v in &w.vertices {
                acc = acc.union_point(*v);
            }
        }
        for j in &self.junctions {
            acc = acc.union_point(j.location);
        }
        for p in &self.ports {
            acc = acc.union(CoordRect::from_center(p.location, Coord::from_raw(0), p.height));
            let end = if p.style >= 4 {
                CoordPoint::new(p.location.x, p.location.y + p.width)
            } else {
                CoordPoint::new(p.location.x + p.width, p.location.y)
            };
            acc = acc.union_point(end);
        }
        for ss in &self.sheet_symbols {
            acc = acc.union_point(ss.location).union_point(CoordPoint::new(
                ss.location.x + ss.x_size,
                ss.location.y - ss.y_size,
            ));
        }
        for hc in &self.harness_connectors {
            acc = acc.union_point(hc.location).union_point(CoordPoint::new(
                hc.location.x + hc.x_size,
                hc.location.y - hc.y_size,
            ));
        }
        for sh in &self.signal_harnesses {
            for v in &sh.vertices {
                acc = acc.union_point(*v);
            }
        }
        for l in &self.net_labels {
            acc = acc.union_point(l.location);
        }
        for p in &self.power_objects {
            acc = acc.union_point(p.location);
        }
        for l in &self.labels {
            acc = acc.union_point(l.location);
        }
        // The page itself, so a render frames the whole sheet rather than just its content.
        if let Some(sheet) = self.sheet() {
            acc = acc.union(sheet.rect());
        }
        acc
    }
}

/// Standard sheet sizes in sheet units (10 mil), landscape, indexed by `SheetStyle`:
/// A4, A3, A2, A1, A0, A, B, C, D, E, Letter, Legal, Tabloid, OrCAD A..E.
const STANDARD_SHEETS: [(i32, i32); 18] = [
    (1150, 760),
    (1550, 1110),
    (2230, 1570),
    (3150, 2230),
    (4460, 3150),
    (950, 750),
    (1500, 950),
    (2000, 1500),
    (3200, 2000),
    (4200, 3200),
    (1100, 850),
    (1400, 850),
    (1700, 1100),
    (990, 790),
    (1540, 990),
    (2060, 1560),
    (3260, 2060),
    (4280, 3280),
];

/// Reference-zone layout of the standard sheets: (columns, rows, border width in sheet units).
const STANDARD_ZONES: [(u32, u32, i32); 18] = [
    (4, 4, 20),
    (5, 4, 20),
    (6, 5, 30),
    (8, 6, 30),
    (10, 7, 30),
    (4, 4, 20),
    (6, 4, 20),
    (6, 4, 30),
    (8, 4, 30),
    (16, 4, 40),
    (4, 4, 20),
    (5, 4, 20),
    (6, 4, 30),
    (4, 4, 20),
    (6, 4, 30),
    (6, 4, 30),
    (8, 4, 30),
    (10, 5, 30),
];

/// Display names of the standard sheet styles, as the title block shows them.
const STANDARD_SHEET_NAMES: [&str; 18] = [
    "A4", "A3", "A2", "A1", "A0", "A", "B", "C", "D", "E", "Letter", "Legal", "Tabloid",
    "OrCAD A", "OrCAD B", "OrCAD C", "OrCAD D", "OrCAD E",
];

/// Upper bound on reference zones per side.
const MAX_ZONES: u32 = 64;

/// Page setup of a schematic sheet, parsed from the sheet record (`RECORD=31`).
///
/// Sheet units are 10 mil; the page spans `(0, 0)` to `(width, height)`.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetInfo {
    pub width: Coord,
    pub height: Coord,
    /// Standard style name (`"A4"`, `"Letter"`, ...), or `None` for a custom size.
    pub style_name: Option<&'static str>,
    /// Paper colour (Altium BGR).
    pub area_color: i32,
    /// Border / title-block line colour (Altium BGR).
    pub border_color: i32,
    pub border_on: bool,
    pub title_block_on: bool,
    /// `true` for the ANSI title block, `false` for Altium's standard one.
    pub ansi_title_block: bool,
    pub reference_zones_on: bool,
    pub zones_x: u32,
    pub zones_y: u32,
    /// Width of the border band that carries the zone labels.
    pub margin: Coord,
    /// Visible grid pitch, when the grid is turned on.
    pub visible_grid: Option<Coord>,
    /// Font id used for text that has no font of its own (pins, zone labels).
    pub system_font: i32,
}

impl SheetInfo {
    /// Parse the sheet record. Keys are matched case-insensitively.
    pub fn from_settings(settings: &BTreeMap<String, String>) -> Self {
        let get = |k: &str| {
            settings
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        let flag = |k: &str| get(k).is_some_and(|v| v.eq_ignore_ascii_case("T"));
        let int = |k: &str| get(k).and_then(|v| v.trim().parse::<i64>().ok());
        // Whole sheet units plus the optional `_Frac` part (1/100000 unit).
        let units = |k: &str| {
            int(k).map(|w| {
                let frac = int(&format!("{k}_Frac")).unwrap_or(0);
                let raw = w.saturating_mul(100_000).saturating_add(frac);
                Coord::from_raw(raw.clamp(0, i32::MAX as i64) as i32)
            })
        };
        let style = int("SheetStyle")
            .filter(|s| (0..STANDARD_SHEETS.len() as i64).contains(s))
            .unwrap_or(0) as usize;
        let custom = flag("UseCustomSheet");
        let portrait = int("WorkspaceOrientation") == Some(1);
        let (sw, sh) = STANDARD_SHEETS[style];
        let (mut width, mut height) = (
            Coord::from_raw(sw * 100_000),
            Coord::from_raw(sh * 100_000),
        );
        let (mut zones_x, mut zones_y, margin) = STANDARD_ZONES[style];
        let mut margin = Coord::from_raw(margin * 100_000);
        if custom {
            width = units("CustomX").filter(|c| c.to_raw() > 0).unwrap_or(width);
            height = units("CustomY").filter(|c| c.to_raw() > 0).unwrap_or(height);
            let zones = |k: &str| int(k).filter(|z| *z > 0).map(|z| z.min(i64::from(MAX_ZONES)) as u32);
            zones_x = zones("CustomXZones").unwrap_or(zones_x);
            zones_y = zones("CustomYZones").unwrap_or(zones_y);
            margin = units("CustomMarginWidth").unwrap_or(margin);
        } else if portrait {
            std::mem::swap(&mut width, &mut height);
            std::mem::swap(&mut zones_x, &mut zones_y);
        }
        Self {
            width,
            height,
            style_name: (!custom).then_some(STANDARD_SHEET_NAMES[style]),
            area_color: int("AreaColor").map_or(0xF8FCFF, |c| c as i32),
            border_color: int("Color").map_or(0, |c| c as i32),
            // Like Altium's other flags, `BorderOn` is written only when set.
            border_on: flag("BorderOn"),
            title_block_on: flag("TitleBlockOn"),
            ansi_title_block: int("DocumentBorderStyle") == Some(1),
            // Read inverted: sheets that show zones leave the key out, while libraries,
            // whose editor shows none, store `T`.
            reference_zones_on: !flag("ReferenceZonesOn"),
            // Altium's sheet setup offers at most a few dozen zones per side; anything
            // larger is a damaged record.
            zones_x: zones_x.clamp(1, MAX_ZONES),
            zones_y: zones_y.clamp(1, MAX_ZONES),
            margin,
            visible_grid: flag("VisibleGridOn")
                .then(|| units("VisibleGridSize"))
                .flatten()
                .filter(|g| g.to_raw() > 0),
            system_font: int("SystemFont").map_or(1, |f| f as i32),
        }
    }

    /// The page rectangle, bottom-left at the origin.
    pub fn rect(&self) -> CoordRect {
        CoordRect::from_xyxy(Coord::ZERO, Coord::ZERO, self.width, self.height)
    }
}

impl Document {
    /// Page setup, when the document carries a sheet record.
    pub fn sheet(&self) -> Option<SheetInfo> {
        self.sheet_settings.as_ref().map(SheetInfo::from_settings)
    }
}

#[cfg(test)]
mod sheet_tests {
    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn standard_sheet_sizes_and_zones() {
        let s = SheetInfo::from_settings(&settings(&[("SheetStyle", "10"), ("BorderOn", "T")]));
        assert_eq!((s.width.to_mils(), s.height.to_mils()), (11000.0, 8500.0));
        assert_eq!(s.style_name, Some("Letter"));
        assert!(s.border_on && s.reference_zones_on && !s.title_block_on);
        // Flags are written only when set.
        assert!(!SheetInfo::from_settings(&settings(&[("SheetStyle", "10")])).border_on);
        assert_eq!((s.zones_x, s.zones_y), (4, 4));
    }

    #[test]
    fn custom_sheet_overrides_style() {
        let s = SheetInfo::from_settings(&settings(&[
            ("SheetStyle", "3"),
            ("UseCustomSheet", "T"),
            ("CustomX", "1200"),
            ("CustomY", "900"),
            ("CustomXZones", "3"),
            ("CustomYZones", "2"),
            ("CustomMarginWidth", "15"),
            ("VisibleGridOn", "T"),
            ("VisibleGridSize", "10"),
        ]));
        assert_eq!((s.width.to_mils(), s.height.to_mils()), (12000.0, 9000.0));
        assert_eq!(s.style_name, None);
        assert_eq!((s.zones_x, s.zones_y), (3, 2));
        assert_eq!(s.margin.to_mils(), 150.0);
        assert_eq!(s.visible_grid.map(|g| g.to_mils()), Some(100.0));
    }

    #[test]
    fn damaged_values_are_bounded() {
        let s = SheetInfo::from_settings(&settings(&[
            ("UseCustomSheet", "T"),
            ("CustomX", "999999999999999999"),
            ("CustomY", "-5"),
            ("CustomXZones", "100000000"),
            ("CustomMarginWidth", "999999999999"),
        ]));
        assert_eq!(s.width.to_raw(), i32::MAX);
        assert!(s.height.to_raw() > 0, "falls back to the style height");
        assert_eq!(s.zones_x, MAX_ZONES);
        assert_eq!(s.margin.to_raw(), i32::MAX);
    }

    #[test]
    fn portrait_swaps_standard_sizes() {
        let s = SheetInfo::from_settings(&settings(&[
            ("SheetStyle", "0"),
            ("WorkspaceOrientation", "1"),
        ]));
        assert!(s.height > s.width);
    }

    #[test]
    fn bounds_cover_standard_sheet() {
        let doc = Document {
            sheet_settings: Some(settings(&[("SheetStyle", "0")])),
            ..Document::default()
        };
        let b = doc.bounds();
        assert_eq!(b.width().to_mils(), 11500.0);
        assert_eq!(b.height().to_mils(), 7600.0);
    }
}
