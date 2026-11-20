//! Draftsman drawings (`.PCBDwf`).
//!
//! On disk: an `lz4net` chunk stream ([`lz4`]) around one UTF-8 XML document
//! written by .NET `DataContractSerializer` (root `<Document>` in the
//! `Altium.Designer.PcbDrawing.DataSerialization.V1` namespace). A file that
//! starts with `<` is read as the bare XML and written back the same way.
//!
//! The XML is kept as a lossless element tree ([`xml::Element`]); member
//! order is positional in DataContract XML, so edits must keep it. Lengths
//! and positions are WPF device-independent pixels (1/96 inch, see
//! [`DIP_PER_MM`]); page coordinates for page items, board coordinates (the
//! PCB's own origin) inside board-derived data.
//!
//! Main members of `<Document>`:
//! - `Pages/Page`: sheet size and template, then `Items/Item` with `i:type`
//!   naming the drawing object (`BoardAssemblyViewData`, `Note`,
//!   `LinearDimension`, ...). Board views carry placement, scale, side and
//!   per-component display settings; their geometry comes from the cached
//!   board information below.
//! - `BoardAssemblyInformation`, `BoardFabricationInformation`,
//!   `BoardLayersGeometryInformation`, `BillOfMaterialsInformation`: board
//!   data cached from the source PcbDoc at the last update (`LastUpdate`).
//! - `FontStyles` / `LineStyles` / `FillStyles` / `ArrowStyles`: styles that
//!   items reference by `Id`; `Parameters`: document parameters;
//!   `DocumentOptions`; table settings (`LayerStackLogic`, `DrillTableLogic`,
//!   `BillOfMaterialsLogic`).

pub mod lz4;
pub mod xml;

use crate::error::{Error, Result};
pub use xml::Element;

/// Device-independent pixels (1/96 inch) per millimetre.
pub const DIP_PER_MM: f64 = 96.0 / 25.4;

pub fn dip_to_mm(v: f64) -> f64 {
    v / DIP_PER_MM
}

pub fn mm_to_dip(v: f64) -> f64 {
    v * DIP_PER_MM
}

/// How the XML is stored on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Container {
    /// `lz4net` chunk stream (what Draftsman writes).
    #[default]
    Lz4,
    /// Bare XML.
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PcbDrawing {
    pub container: Container,
    /// The XML text started with a UTF-8 byte-order mark (written back the same way).
    pub bom: bool,
    /// `<?xml ...?>` declaration, if the document had one.
    pub declaration: Option<String>,
    /// `<Document>`.
    pub root: Element,
}

impl PcbDrawing {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let (container, xml_bytes) = if body.first() == Some(&b'<') {
            (Container::Plain, bytes)
        } else {
            (Container::Lz4, lz4::decode_stream(&bytes)?)
        };
        let text = String::from_utf8(xml_bytes).map_err(|e| Error::Encoding(format!("Draftsman XML: {e}")))?;
        let mut drawing = Self::from_xml(&text, container)?;
        drawing.bom = text.starts_with('\u{FEFF}');
        Ok(drawing)
    }

    pub fn from_xml(text: &str, container: Container) -> Result<Self> {
        let (declaration, root) = xml::parse(text)?;
        if root.local_name() != "Document" {
            return Err(Error::corrupt(format!("Draftsman: root element is <{}>, expected <Document>", root.name)));
        }
        Ok(Self { container, bom: false, declaration, root })
    }

    /// The XML text exactly as it is stored inside the container.
    pub fn to_xml(&self) -> String {
        let xml = xml::write(self.declaration.as_deref(), &self.root);
        if self.bom { format!("\u{FEFF}{xml}") } else { xml }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let text = self.to_xml();
        Ok(match self.container {
            Container::Lz4 => lz4::encode_stream(text.as_bytes()),
            Container::Plain => text.into_bytes(),
        })
    }

    /// `FormatVersion` (Draftsman file-format revision).
    pub fn format_version(&self) -> Option<&str> {
        self.root.text_at("FormatVersion")
    }

    /// Path of the PcbDoc the drawing was made from, as recorded by Draftsman.
    pub fn source_document(&self) -> Option<&str> {
        self.root.text_at("SourceDocumentName")
    }

    pub fn document_id(&self) -> Option<&str> {
        self.root.text_at("DocumentId")
    }

    /// When the cached board data was last refreshed from the PcbDoc.
    pub fn last_update(&self) -> Option<&str> {
        self.root.text_at("LastUpdate")
    }

    pub fn pages(&self) -> impl Iterator<Item = Page<'_>> {
        self.root.path("Pages").into_iter().flat_map(|p| p.children_named("Page")).map(|el| Page { el })
    }

    /// Document parameters (`Parameters/DrawingDocumentParameterData`) as
    /// name / value pairs.
    pub fn parameters(&self) -> Vec<(&str, &str)> {
        self.root
            .path("Parameters")
            .into_iter()
            .flat_map(|p| p.children.iter())
            .filter_map(|p| Some((p.text_at("Name")?, p.text_at("Value").unwrap_or(""))))
            .collect()
    }
}

/// One drawing sheet.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub el: &'a Element,
}

impl<'a> Page<'a> {
    pub fn id(&self) -> Option<&'a str> {
        self.el.text_at("Id")
    }

    /// Sheet size in millimetres (width, height).
    pub fn size_mm(&self) -> Option<(f64, f64)> {
        Some((dip_to_mm(self.el.f64_at("Size/Width")?), dip_to_mm(self.el.f64_at("Size/Height")?)))
    }

    /// Standard sheet name (`Letter`, `A3`, ...) when the size is a standard one.
    pub fn standard_size(&self) -> Option<&'a str> {
        self.el.text_at("StandardSizeName")
    }

    pub fn template(&self) -> Option<&'a str> {
        self.el.text_at("TemplateFileName")
    }

    pub fn items(&self) -> impl Iterator<Item = PageItem<'a>> + 'a {
        self.el.path("Items").into_iter().flat_map(|p| p.children_named("Item")).map(|el| PageItem { el })
    }
}

/// One object on a page (`Items/Item`).
#[derive(Debug, Clone, Copy)]
pub struct PageItem<'a> {
    pub el: &'a Element,
}

impl<'a> PageItem<'a> {
    /// The item's DataContract type (`i:type`): `BoardAssemblyViewData`,
    /// `Note`, `LinearDimension`, ...
    pub fn kind(&self) -> &'a str {
        self.el.type_name().unwrap_or("")
    }

    pub fn id(&self) -> Option<&'a str> {
        self.el.text_at("Id")
    }

    /// Placement on the page in millimetres: `Location` for views,
    /// `StartPoint` for notes.
    pub fn location_mm(&self) -> Option<(f64, f64)> {
        ["Location", "StartPoint"].iter().find_map(|k| {
            Some((dip_to_mm(self.el.f64_at(&format!("{k}/X"))?), dip_to_mm(self.el.f64_at(&format!("{k}/Y"))?)))
        })
    }

    /// Board views: `Top`, `Bottom`, `Front`, ...
    pub fn view_side(&self) -> Option<&'a str> {
        self.el.text_at("ViewSide")
    }

    /// Board views: scale as (numerator, denominator); Draftsman spells the
    /// member `Numenator`.
    pub fn scale(&self) -> Option<(f64, f64)> {
        Some((self.el.f64_at("Scale/Numenator")?, self.el.f64_at("Scale/Denominator")?))
    }

    /// Notes: the text of each numbered element.
    pub fn note_texts(&self) -> Vec<&'a str> {
        self.el
            .path("Elements")
            .into_iter()
            .flat_map(|e| e.children_named("NoteElement"))
            .filter_map(|e| e.text_at("Text"))
            .collect()
    }
}

#[cfg(feature = "serde")]
mod serde_impl {
    //! `{"container": "lz4" | "plain", "declaration": .., "Document": {..}}`,
    //! with the document in the natural JSON of [`super::xml::natural`].
    use super::{Container, PcbDrawing};
    use crate::draftsman::xml::natural::{Content, ElementSeed};
    use serde::de::{self, MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::fmt;

    impl Serialize for PcbDrawing {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut m = s.serialize_map(None)?;
            m.serialize_entry("container", match self.container {
                Container::Lz4 => "lz4",
                Container::Plain => "plain",
            })?;
            if self.bom {
                m.serialize_entry("bom", &true)?;
            }
            if let Some(d) = &self.declaration {
                m.serialize_entry("declaration", d)?;
            }
            m.serialize_entry(&self.root.name, &Content(&self.root))?;
            m.end()
        }
    }

    struct DrawingVisitor;

    impl<'de> Visitor<'de> for DrawingVisitor {
        type Value = PcbDrawing;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a Draftsman drawing object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PcbDrawing, A::Error> {
            let mut d = PcbDrawing::default();
            let mut root = None;
            while let Some(k) = map.next_key::<String>()? {
                match k.as_str() {
                    "container" => {
                        d.container = match map.next_value::<String>()?.as_str() {
                            "lz4" => Container::Lz4,
                            "plain" => Container::Plain,
                            other => return Err(de::Error::custom(format!("unknown container {other:?}"))),
                        }
                    }
                    "bom" => d.bom = map.next_value()?,
                    "declaration" => d.declaration = map.next_value()?,
                    _ => {
                        if root.is_some() {
                            return Err(de::Error::custom(format!("second root element {k:?}")));
                        }
                        root = Some(map.next_value_seed(ElementSeed(k))?);
                    }
                }
            }
            d.root = root.ok_or_else(|| de::Error::custom("missing the root element"))?;
            if d.root.local_name() != "Document" {
                return Err(de::Error::custom(format!("root element is {:?}, expected Document", d.root.name)));
            }
            Ok(d)
        }
    }

    impl<'de> Deserialize<'de> for PcbDrawing {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<PcbDrawing, D::Error> {
            d.deserialize_map(DrawingVisitor)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = concat!(
        r#"<Document xmlns="http://schemas.datacontract.org/2004/07/Altium.Designer.PcbDrawing.DataSerialization.V1" "#,
        r#"xmlns:i="http://www.w3.org/2001/XMLSchema-instance"><Id>0</Id><DocumentId>ABCDEFGH</DocumentId>"#,
        "<FormatVersion>24</FormatVersion><LastUpdate>2001-02-03T04:05:06Z</LastUpdate>",
        "<Pages><Page><Id>2</Id><Items>",
        r#"<Item i:type="BoardAssemblyViewData"><Id>10</Id><Location><X>96</X><Y>192</Y></Location>"#,
        "<Scale><Denominator>1</Denominator><Numenator>2</Numenator></Scale><ViewSide>Bottom</ViewSide></Item>",
        r#"<Item i:type="Note"><Id>11</Id><Elements><NoteElement><Text>First.</Text></NoteElement>"#,
        "<NoteElement><Text>Second.</Text></NoteElement></Elements>",
        "<StartPoint><X>37.795275590551185</X><Y>0</Y></StartPoint></Item>",
        "</Items><Size><Height>816.3779527559057</Height><Width>1054.4881889763778</Width></Size>",
        "<StandardSizeName>Letter</StandardSizeName></Page></Pages>",
        "<Parameters><DrawingDocumentParameterData><Name>Title</Name><Value>Board</Value></DrawingDocumentParameterData>",
        "<DrawingDocumentParameterData><Name>Author</Name><Value/></DrawingDocumentParameterData></Parameters>",
        r#"<SourceDocumentName>C:\x\Board.PcbDoc</SourceDocumentName><VaultGUID i:nil="true"/></Document>"#
    );

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn container_round_trips() {
        let d = PcbDrawing::from_xml(DOC, Container::Lz4).unwrap();
        let bytes = d.to_bytes().unwrap();
        assert_ne!(bytes.first(), Some(&b'<'));
        let back = PcbDrawing::from_bytes(bytes).unwrap();
        assert_eq!(back, d);
        assert_eq!(back.to_xml(), DOC);

        let plain = PcbDrawing::from_bytes(DOC.as_bytes().to_vec()).unwrap();
        assert_eq!(plain.container, Container::Plain);
        assert_eq!(plain.to_bytes().unwrap(), DOC.as_bytes());
    }

    #[test]
    fn views() {
        let d = PcbDrawing::from_xml(DOC, Container::Lz4).unwrap();
        assert_eq!(d.format_version(), Some("24"));
        assert_eq!(d.document_id(), Some("ABCDEFGH"));
        assert_eq!(d.source_document(), Some(r"C:\x\Board.PcbDoc"));
        assert_eq!(d.parameters(), vec![("Title", "Board"), ("Author", "")]);
        let pages: Vec<_> = d.pages().collect();
        assert_eq!(pages.len(), 1);
        let (w, h) = pages[0].size_mm().unwrap();
        assert!(close(w, 279.0) && close(h, 216.0), "{w} x {h}");
        assert_eq!(pages[0].standard_size(), Some("Letter"));
        let items: Vec<_> = pages[0].items().collect();
        assert_eq!(items.iter().map(|i| i.kind()).collect::<Vec<_>>(), ["BoardAssemblyViewData", "Note"]);
        let (x, y) = items[0].location_mm().unwrap();
        assert!(close(x, 25.4) && close(y, 50.8));
        assert_eq!(items[0].scale(), Some((2.0, 1.0)));
        assert_eq!(items[0].view_side(), Some("Bottom"));
        assert!(close(items[1].location_mm().unwrap().0, 10.0));
        assert_eq!(items[1].note_texts(), ["First.", "Second."]);
    }

    #[test]
    fn byte_order_mark_survives() {
        let with_bom = format!("\u{FEFF}{DOC}");
        let plain = PcbDrawing::from_bytes(with_bom.clone().into_bytes()).unwrap();
        assert!(plain.bom);
        assert_eq!(plain.to_bytes().unwrap(), with_bom.as_bytes());
        let packed = PcbDrawing::from_bytes(lz4::encode_stream(with_bom.as_bytes())).unwrap();
        assert!(packed.bom && packed.container == Container::Lz4);
        assert_eq!(packed.to_xml(), with_bom);
    }

    #[test]
    fn rejects_other_roots() {
        assert!(PcbDrawing::from_xml("<Other/>", Container::Plain).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn json_round_trips_in_order() {
        let d = PcbDrawing::from_xml(DOC, Container::Lz4).unwrap();
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.starts_with(r#"{"container":"lz4","Document":{"@xmlns":"#), "{json}");
        let back: PcbDrawing = serde_json::from_str(&json).unwrap();
        assert_eq!(back, d);
        assert_eq!(back.to_xml(), DOC);
    }
}
