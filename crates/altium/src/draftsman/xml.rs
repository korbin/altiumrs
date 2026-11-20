//! Lossless element tree for the XML Draftsman writes (.NET
//! `DataContractSerializer` output): elements, attributes and leaf text only.
//! Element and attribute order, prefixes and `<x/>` empty elements survive a
//! parse / write round trip byte for byte. Comments, CDATA, processing
//! instructions and mixed content are rejected rather than dropped.

use crate::error::{Error, Result};

/// `xmlns:i` instance namespace attributes (`i:type`, `i:nil`).
pub const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Element {
    /// Qualified name as written (`Document`, `a:m_Item1`).
    pub name: String,
    /// Attributes in document order (`xmlns:a`, `i:type`, `i:nil`, ...).
    pub attributes: Vec<(String, String)>,
    /// Text of a leaf element (empty for elements with children).
    pub text: String,
    pub children: Vec<Element>,
}

impl Element {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), ..Self::default() }
    }

    pub fn leaf(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self { name: name.into(), text: text.into(), ..Self::default() }
    }

    /// Name without its namespace prefix.
    pub fn local_name(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// `i:type` of a polymorphic member, without prefix (`Note`,
    /// `BoardAssemblyViewData`, ...).
    pub fn type_name(&self) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(k, _)| k.ends_with(":type"))
            .map(|(_, v)| v.rsplit(':').next().unwrap_or(v))
    }

    /// `i:nil="true"`: the member is null.
    pub fn is_nil(&self) -> bool {
        self.attributes.iter().any(|(k, v)| k.ends_with(":nil") && v == "true")
    }

    /// First child with this local name.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.local_name() == name)
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Element> {
        self.children.iter_mut().find(|c| c.local_name() == name)
    }

    /// Children with this local name.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.local_name() == name)
    }

    /// Descend by `/`-separated local names (`"Location/X"`).
    pub fn path(&self, path: &str) -> Option<&Element> {
        path.split('/').filter(|p| !p.is_empty()).try_fold(self, |e, p| e.child(p))
    }

    /// Text at a path, `None` when missing or nil.
    pub fn text_at(&self, path: &str) -> Option<&str> {
        self.path(path).filter(|e| !e.is_nil()).map(|e| e.text.as_str())
    }

    /// Number at a path.
    pub fn f64_at(&self, path: &str) -> Option<f64> {
        self.text_at(path).and_then(|t| t.trim().parse().ok())
    }

    /// Element count of this subtree (itself included).
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Element::count).sum::<usize>()
    }
}

fn unescape(s: &str) -> Result<String> {
    if !s.contains('&') {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        let tail = &rest[p..];
        let end = tail.find(';').ok_or_else(|| Error::corrupt("XML: unterminated entity"))?;
        let ent = &tail[1..end];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let code = if let Some(h) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(h, 16).ok()
                } else if let Some(d) = ent.strip_prefix('#') {
                    d.parse().ok()
                } else {
                    None
                };
                let ch = code.and_then(char::from_u32).ok_or_else(|| Error::corrupt(format!("XML: unknown entity &{ent};")))?;
                out.push(ch);
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn escape_text(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(c),
        }
    }
}

fn escape_attr(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(c),
        }
    }
}

const MAX_DEPTH: usize = 512;

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, what: &str) -> Error {
        Error::corrupt(format!("XML at byte {}: {what}", self.i))
    }

    fn skip_ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn starts(&self, p: &str) -> bool {
        self.b[self.i..].starts_with(p.as_bytes())
    }

    fn name(&mut self) -> Result<&'a str> {
        let st = self.i;
        while self.i < self.b.len() && !matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>' | b'=') {
            self.i += 1;
        }
        if st == self.i {
            return Err(self.err("expected a name"));
        }
        Ok(&self.s[st..self.i])
    }

    fn element(&mut self, depth: usize) -> Result<Element> {
        if depth > MAX_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        if !self.starts("<") {
            return Err(self.err("expected '<'"));
        }
        self.i += 1;
        let mut e = Element::new(self.name()?);
        loop {
            self.skip_ws();
            match self.b.get(self.i) {
                Some(b'/') => {
                    if self.b.get(self.i + 1) != Some(&b'>') {
                        return Err(self.err("expected '/>'"));
                    }
                    self.i += 2;
                    return Ok(e);
                }
                Some(b'>') => {
                    self.i += 1;
                    break;
                }
                Some(_) => {
                    let k = self.name()?;
                    self.skip_ws();
                    if self.b.get(self.i) != Some(&b'=') {
                        return Err(self.err("expected '=' after attribute name"));
                    }
                    self.i += 1;
                    self.skip_ws();
                    let q = *self.b.get(self.i).ok_or_else(|| self.err("truncated attribute"))?;
                    if q != b'"' && q != b'\'' {
                        return Err(self.err("expected a quoted attribute value"));
                    }
                    self.i += 1;
                    let st = self.i;
                    while self.i < self.b.len() && self.b[self.i] != q {
                        self.i += 1;
                    }
                    if self.i >= self.b.len() {
                        return Err(self.err("unterminated attribute value"));
                    }
                    let v = unescape(&self.s[st..self.i])?;
                    self.i += 1;
                    e.attributes.push((k.to_string(), v));
                }
                None => return Err(self.err("truncated start tag")),
            }
        }
        let mut text = String::new();
        loop {
            if self.i >= self.b.len() {
                return Err(self.err(&format!("missing </{}>", e.name)));
            }
            if self.starts("</") {
                self.i += 2;
                let n = self.name()?;
                if n != e.name {
                    return Err(self.err(&format!("</{n}> closes <{}>", e.name)));
                }
                self.skip_ws();
                if self.b.get(self.i) != Some(&b'>') {
                    return Err(self.err("expected '>'"));
                }
                self.i += 1;
                break;
            }
            if self.starts("<!--") || self.starts("<![CDATA[") || self.starts("<?") || self.starts("<!") {
                return Err(Error::unsupported("XML comments / CDATA / processing instructions in a Draftsman document", None));
            }
            if self.starts("<") {
                e.children.push(self.element(depth + 1)?);
                continue;
            }
            let st = self.i;
            while self.i < self.b.len() && self.b[self.i] != b'<' {
                self.i += 1;
            }
            text.push_str(&unescape(&self.s[st..self.i])?);
        }
        if e.children.is_empty() {
            e.text = text;
        } else if !text.trim().is_empty() {
            return Err(Error::unsupported(format!("XML mixed content in <{}>", e.name), None));
        }
        Ok(e)
    }
}

/// Parse a document: optional `<?xml ...?>` declaration (returned verbatim),
/// then one root element. Whitespace between elements is ignored.
pub fn parse(text: &str) -> Result<(Option<String>, Element)> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut p = Parser { s: text, b: text.as_bytes(), i: 0 };
    p.skip_ws();
    let mut decl = None;
    if p.starts("<?xml") {
        let end = text[p.i..].find("?>").ok_or_else(|| p.err("unterminated XML declaration"))?;
        decl = Some(text[p.i..p.i + end + 2].to_string());
        p.i += end + 2;
        p.skip_ws();
    }
    let root = p.element(0)?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err(p.err("content after the root element"));
    }
    Ok((decl, root))
}

fn write_element(out: &mut String, e: &Element) {
    out.push('<');
    out.push_str(&e.name);
    for (k, v) in &e.attributes {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        escape_attr(out, v);
        out.push('"');
    }
    if e.text.is_empty() && e.children.is_empty() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    escape_text(out, &e.text);
    for c in &e.children {
        write_element(out, c);
    }
    out.push_str("</");
    out.push_str(&e.name);
    out.push('>');
}

/// Serialize without added whitespace, as Draftsman writes it.
pub fn write(decl: Option<&str>, root: &Element) -> String {
    let mut out = String::new();
    if let Some(d) = decl {
        out.push_str(d);
    }
    write_element(&mut out, root);
    out
}

#[cfg(feature = "serde")]
pub(crate) mod natural {
    //! "Natural" JSON for an element's content: a leaf without attributes is
    //! its text; anything else is an object with `@attribute` keys, `#text`
    //! when a leaf also has attributes, then one key per child in document
    //! order, consecutive same-named children collapsing into an array. Object
    //! key order is significant (DataContract members are positional).
    use super::Element;
    use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
    use serde::ser::{SerializeMap, SerializeSeq};
    use serde::{Deserializer, Serialize, Serializer};
    use std::fmt;

    pub struct Content<'a>(pub &'a Element);

    struct Run<'a>(&'a [Element]);

    impl Serialize for Run<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut seq = s.serialize_seq(Some(self.0.len()))?;
            for e in self.0 {
                seq.serialize_element(&Content(e))?;
            }
            seq.end()
        }
    }

    impl Serialize for Content<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let e = self.0;
            if e.attributes.is_empty() && e.children.is_empty() {
                return s.serialize_str(&e.text);
            }
            let mut m = s.serialize_map(None)?;
            for (k, v) in &e.attributes {
                m.serialize_entry(&format!("@{k}"), v)?;
            }
            if !e.text.is_empty() {
                m.serialize_entry("#text", &e.text)?;
            }
            let mut i = 0;
            while i < e.children.len() {
                let mut j = i + 1;
                while j < e.children.len() && e.children[j].name == e.children[i].name {
                    j += 1;
                }
                if j - i == 1 {
                    m.serialize_entry(&e.children[i].name, &Content(&e.children[i]))?;
                } else {
                    m.serialize_entry(&e.children[i].name, &Run(&e.children[i..j]))?;
                }
                i = j;
            }
            m.end()
        }
    }

    /// Deserialize the content of one element named `name`.
    pub struct ElementSeed(pub String);

    /// Deserialize one or more (array) elements named `name`.
    pub struct ElementsSeed(pub String);

    struct ElementVisitor(String);

    impl ElementVisitor {
        fn leaf<E>(self, text: String) -> Result<Element, E> {
            Ok(Element::leaf(self.0, text))
        }
    }

    impl<'de> Visitor<'de> for ElementVisitor {
        type Value = Element;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "the text or object content of <{}>", self.0)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Element, E> {
            self.leaf(v.to_string())
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Element, E> {
            self.leaf(v)
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Element, E> {
            self.leaf(v.to_string())
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Element, E> {
            self.leaf(v.to_string())
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Element, E> {
            self.leaf(v.to_string())
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Element, E> {
            self.leaf(v.to_string())
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Element, A::Error> {
            let mut e = Element::new(self.0);
            while let Some(k) = map.next_key::<String>()? {
                if let Some(a) = k.strip_prefix('@') {
                    let v: String = map.next_value()?;
                    e.attributes.push((a.to_string(), v));
                } else if k == "#text" {
                    e.text = map.next_value()?;
                } else {
                    let kids = map.next_value_seed(ElementsSeed(k))?;
                    e.children.extend(kids);
                }
            }
            if !e.children.is_empty() && !e.text.is_empty() {
                return Err(de::Error::custom(format!("<{}> has both #text and children", e.name)));
            }
            Ok(e)
        }
    }

    impl<'de> DeserializeSeed<'de> for ElementSeed {
        type Value = Element;

        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Element, D::Error> {
            d.deserialize_any(ElementVisitor(self.0))
        }
    }

    struct ElementsVisitor(String);

    impl<'de> Visitor<'de> for ElementsVisitor {
        type Value = Vec<Element>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "the content of <{}>, or an array of them", self.0)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Element>, A::Error> {
            let mut v = Vec::new();
            while let Some(e) = seq.next_element_seed(ElementSeed(self.0.clone()))? {
                v.push(e);
            }
            Ok(v)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_str(v).map(|e| vec![e])
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_string(v).map(|e| vec![e])
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_bool(v).map(|e| vec![e])
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_i64(v).map(|e| vec![e])
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_u64(v).map(|e| vec![e])
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Vec<Element>, E> {
            ElementVisitor(self.0).visit_f64(v).map(|e| vec![e])
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Vec<Element>, A::Error> {
            ElementVisitor(self.0).visit_map(map).map(|e| vec![e])
        }
    }

    impl<'de> DeserializeSeed<'de> for ElementsSeed {
        type Value = Vec<Element>;

        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Vec<Element>, D::Error> {
            d.deserialize_any(ElementsVisitor(self.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = concat!(
        r#"<Document xmlns="http://schemas.datacontract.org/2004/07/X.V1" xmlns:i="http://www.w3.org/2001/XMLSchema-instance">"#,
        "<Id>0</Id><Empty/><Nil i:nil=\"true\"/>",
        r#"<Items><Item i:type="Note"><Id>3</Id><Text>R &amp; D &lt;1&gt; 4.7µF</Text></Item>"#,
        r#"<Item i:type="LinearDimension"><Id>349</Id></Item></Items>"#,
        r#"<Pair xmlns:a="http://schemas.datacontract.org/2004/07/System"><a:m_Item1>x</a:m_Item1></Pair>"#,
        "</Document>"
    );

    #[test]
    fn round_trips_byte_for_byte() {
        let (decl, root) = parse(SAMPLE).unwrap();
        assert!(decl.is_none());
        assert_eq!(write(None, &root), SAMPLE);
    }

    #[test]
    fn accessors() {
        let (_, root) = parse(SAMPLE).unwrap();
        assert_eq!(root.text_at("Id"), Some("0"));
        assert!(root.child("Nil").unwrap().is_nil());
        assert_eq!(root.text_at("Nil"), None);
        let items: Vec<_> = root.path("Items").unwrap().children_named("Item").collect();
        assert_eq!(items.iter().map(|e| e.type_name().unwrap()).collect::<Vec<_>>(), ["Note", "LinearDimension"]);
        assert_eq!(items[0].text_at("Text"), Some("R & D <1> 4.7µF"));
        assert_eq!(root.path("Pair/m_Item1").map(|e| e.text.as_str()), Some("x"));
        assert_eq!(root.count(), 12);
    }

    #[test]
    fn declaration_and_whitespace_are_tolerated() {
        let text = "\u{FEFF}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<A>\n  <B>1</B>\n</A>\n";
        let (decl, root) = parse(text).unwrap();
        assert_eq!(decl.as_deref(), Some("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        assert_eq!(write(None, &root), "<A><B>1</B></A>");
    }

    #[test]
    fn unsupported_constructs_are_errors() {
        assert!(parse("<A><!-- c --></A>").is_err());
        assert!(parse("<A>x<B/></A>").is_err(), "mixed content");
        assert!(parse("<A><B></A>").is_err());
        assert!(parse("<A/><B/>").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn natural_json_round_trips() {
        use serde::de::DeserializeSeed;
        let (_, root) = parse(SAMPLE).unwrap();
        let json = serde_json::to_string(&natural::Content(&root)).unwrap();
        assert!(json.starts_with(r#"{"@xmlns":"#), "{json}");
        assert!(json.contains(r#""Nil":{"@i:nil":"true"}"#), "{json}");
        assert!(json.contains(r#""Item":[{"@i:type":"Note","Id":"3""#), "{json}");
        assert!(json.contains(r#""Empty":"""#), "{json}");
        let mut de = serde_json::Deserializer::from_str(&json);
        let back = natural::ElementSeed("Document".into()).deserialize(&mut de).unwrap();
        assert_eq!(back, root);
        assert_eq!(write(None, &back), SAMPLE);
    }
}
