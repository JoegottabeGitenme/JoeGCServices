//! WMS 1.1.1 forms of the capabilities document and of service exceptions,
//! and the `EXCEPTIONS` formats of both versions (WX-036).
//!
//! The service builds one capabilities document, in WMS 1.3.0 form. A 1.1.1
//! client must get the 1.1.1 form instead - a `WMT_MS_Capabilities` document
//! valid against `WMS_MS_Capabilities.dtd` - not the 1.3.0 document with
//! another version number on it. [`capabilities_130_to_111`] derives it from
//! the 1.3.0 document, so the two can never advertise different layers:
//!
//! | 1.3.0                                   | 1.1.1                                         |
//! |-----------------------------------------|-----------------------------------------------|
//! | `WMS_Capabilities` + XML Schema         | `WMT_MS_Capabilities` + DOCTYPE               |
//! | `Service/Name` = `WMS`                  | `OGC:WMS`                                     |
//! | `LayerLimit`, `MaxWidth`, `MaxHeight`   | (not in the DTD) dropped                      |
//! | GetCapabilities `Format` `text/xml`     | `application/vnd.ogc.wms_xml`                 |
//! | `Exception` `XML`/`INIMAGE`/`BLANK`     | `application/vnd.ogc.se_xml` / `_inimage` / `_blank` |
//! | `CRS`                                   | `SRS` (`CRS:84` does not exist in 1.1.1)      |
//! | `EX_GeographicBoundingBox`              | `LatLonBoundingBox minx miny maxx maxy`       |
//! | `BoundingBox CRS="EPSG:4326"` (lat,lon) | `BoundingBox SRS="EPSG:4326"` (lon,lat)       |
//! | `Dimension` with values                 | empty `Dimension` + `Extent` with the values  |
//! | `Min/MaxScaleDenominator`               | dropped                                       |

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use quick_xml::events::Event;
use quick_xml::Reader;
use wms_protocol::xml_escape;

use crate::wms_checks::WmsVersion;

/// MIME type of a WMS 1.1.1 capabilities document.
pub const CAPABILITIES_MIME_111: &str = "application/vnd.ogc.wms_xml";
/// MIME type of a WMS 1.1.1 service exception report.
pub const EXCEPTION_MIME_111: &str = "application/vnd.ogc.se_xml";

const CAPABILITIES_DOCTYPE_111: &str = r#"<!DOCTYPE WMT_MS_Capabilities SYSTEM "http://schemas.opengis.net/wms/1.1.1/WMS_MS_Capabilities.dtd">"#;
const EXCEPTION_DOCTYPE_111: &str = r#"<!DOCTYPE ServiceExceptionReport SYSTEM "http://schemas.opengis.net/wms/1.1.1/exception_1_1_1.dtd">"#;
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

// ============================================================================
// A minimal element tree
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    fn new(name: &str) -> Self {
        Element {
            name: name.to_string(),
            attrs: Vec::new(),
            children: Vec::new(),
        }
    }

    fn leaf(name: &str, text: &str) -> Self {
        let mut element = Element::new(name);
        element.children.push(Node::Text(text.to_string()));
        element
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        self.children
            .iter()
            .filter_map(|node| match node {
                Node::Text(text) => Some(text.as_str()),
                Node::Element(_) => None,
            })
            .collect()
    }

    fn child_text(&self, name: &str) -> Option<String> {
        self.children.iter().find_map(|node| match node {
            Node::Element(child) if child.name == name => Some(child.text()),
            _ => None,
        })
    }

    fn write(&self, out: &mut String) {
        out.push('<');
        out.push_str(&self.name);
        for (key, value) in &self.attrs {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            out.push_str(&xml_escape(value));
            out.push('"');
        }
        if self.children.is_empty() {
            out.push_str("/>\n");
            return;
        }
        out.push('>');
        let only_text = self
            .children
            .iter()
            .all(|node| matches!(node, Node::Text(_)));
        if !only_text {
            out.push('\n');
        }
        for node in &self.children {
            match node {
                Node::Element(child) => child.write(out),
                Node::Text(text) => out.push_str(&xml_escape(text)),
            }
        }
        out.push_str("</");
        out.push_str(&self.name);
        out.push_str(">\n");
    }
}

fn parse_document(xml: &str) -> Result<Element, String> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    fn start(event: &quick_xml::events::BytesStart<'_>) -> Result<Element, String> {
        let mut element = Element::new(&String::from_utf8_lossy(event.name().as_ref()));
        for attribute in event.attributes() {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let value = attribute.unescape_value().map_err(|e| e.to_string())?;
            element.attrs.push((
                String::from_utf8_lossy(attribute.key.as_ref()).into_owned(),
                value.into_owned(),
            ));
        }
        Ok(element)
    }
    fn close(
        element: Element,
        stack: &mut [Element],
        root: &mut Option<Element>,
    ) -> Result<(), String> {
        match stack.last_mut() {
            Some(parent) => parent.children.push(Node::Element(element)),
            None if root.is_none() => *root = Some(element),
            None => return Err("more than one root element".to_string()),
        }
        Ok(())
    }

    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(event) => stack.push(start(&event)?),
            Event::Empty(event) => close(start(&event)?, &mut stack, &mut root)?,
            Event::End(_) => {
                let element = stack.pop().ok_or("unbalanced end tag")?;
                close(element, &mut stack, &mut root)?;
            }
            Event::Text(text) => {
                let text = text.unescape().map_err(|e| e.to_string())?;
                if !text.trim().is_empty() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(Node::Text(text.into_owned()));
                    }
                }
            }
            Event::CData(data) => {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(
                        String::from_utf8_lossy(&data.into_inner()).into_owned(),
                    ));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("unclosed element".to_string());
    }
    root.ok_or_else(|| "no root element".to_string())
}

// ============================================================================
// Capabilities 1.3.0 -> 1.1.1
// ============================================================================

/// The WMS 1.1.1 form of a WMS 1.3.0 capabilities document (see the module
/// docs for the mapping). Text and attribute values pass through unchanged,
/// including a base-URL placeholder.
pub fn capabilities_130_to_111(xml_130: &str) -> Result<String, String> {
    let root = parse_document(xml_130)?;
    if root.name != "WMS_Capabilities" {
        return Err(format!(
            "not a WMS 1.3.0 capabilities document: <{}>",
            root.name
        ));
    }
    let converted = convert(root, "").ok_or("empty document")?;
    let mut out = String::with_capacity(xml_130.len());
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n");
    out.push_str(CAPABILITIES_DOCTYPE_111);
    out.push('\n');
    converted.write(&mut out);
    Ok(out)
}

fn convert_children(children: Vec<Node>, parent: &str) -> Vec<Node> {
    children
        .into_iter()
        .filter_map(|node| match node {
            Node::Element(child) => convert(child, parent).map(Node::Element),
            text => Some(text),
        })
        .collect()
}

/// One element of the 1.3.0 document as its 1.1.1 counterpart; `None` when
/// 1.1.1 has no place for it.
fn convert(mut element: Element, parent: &str) -> Option<Element> {
    match (element.name.as_str(), parent) {
        ("WMS_Capabilities", _) => {
            let mut root = Element::new("WMT_MS_Capabilities");
            root.attrs.push((
                "version".to_string(),
                WmsVersion::V1_1_1.as_str().to_string(),
            ));
            root.children = convert_children(element.children, "WMT_MS_Capabilities");
            Some(root)
        }
        ("Name", "Service") => Some(Element::leaf("Name", "OGC:WMS")),
        ("LayerLimit" | "MaxWidth" | "MaxHeight", "Service") => None,
        ("MinScaleDenominator" | "MaxScaleDenominator", _) => None,
        ("GetCapabilities", "Request") => {
            let mut operation = Element::new("GetCapabilities");
            operation.children.push(Node::Element(Element::leaf(
                "Format",
                CAPABILITIES_MIME_111,
            )));
            operation.children.extend(
                convert_children(element.children, "GetCapabilities")
                    .into_iter()
                    .filter(|node| !matches!(node, Node::Element(e) if e.name == "Format")),
            );
            Some(operation)
        }
        ("Exception", "Capability") => {
            let mut exception = Element::new("Exception");
            for format in [
                EXCEPTION_MIME_111,
                "application/vnd.ogc.se_inimage",
                "application/vnd.ogc.se_blank",
            ] {
                exception
                    .children
                    .push(Node::Element(Element::leaf("Format", format)));
            }
            Some(exception)
        }
        ("OnlineResource", _) => {
            // The DTD fixes xmlns:xlink on the element; written out so that
            // non-validating parsers see the namespace too.
            let mut resource = Element::new("OnlineResource");
            resource
                .attrs
                .push(("xmlns:xlink".to_string(), XLINK_NS.to_string()));
            resource
                .attrs
                .push(("xlink:type".to_string(), "simple".to_string()));
            if let Some(href) = element.attr("xlink:href") {
                resource
                    .attrs
                    .push(("xlink:href".to_string(), href.to_string()));
            }
            Some(resource)
        }
        ("Keyword", _) => {
            element.attrs.clear();
            Some(element)
        }
        ("Layer", _) => Some(convert_layer(element)),
        _ => {
            let name = element.name.clone();
            element.children = convert_children(element.children, &name);
            Some(element)
        }
    }
}

fn convert_layer(layer: Element) -> Element {
    let has_epsg_4326_box = layer.children.iter().any(|node| {
        matches!(node, Node::Element(e)
            if e.name == "BoundingBox" && e.attr("CRS").is_some_and(|c| c.eq_ignore_ascii_case("EPSG:4326")))
    });

    let mut out = Element::new("Layer");
    out.attrs = layer.attrs;
    let mut dimensions: Vec<Node> = Vec::new();
    let mut extents: Vec<Node> = Vec::new();
    let mut dimensions_at: Option<usize> = None;

    for node in layer.children {
        let child = match node {
            Node::Element(child) => child,
            text => {
                out.children.push(text);
                continue;
            }
        };
        match child.name.as_str() {
            "CRS" => {
                let code = child.text();
                if !code.trim().eq_ignore_ascii_case("CRS:84") {
                    out.children
                        .push(Node::Element(Element::leaf("SRS", code.trim())));
                }
            }
            "EX_GeographicBoundingBox" => {
                let mut bbox = Element::new("LatLonBoundingBox");
                for (attr, source) in [
                    ("minx", "westBoundLongitude"),
                    ("miny", "southBoundLatitude"),
                    ("maxx", "eastBoundLongitude"),
                    ("maxy", "northBoundLatitude"),
                ] {
                    bbox.attrs.push((
                        attr.to_string(),
                        child
                            .child_text(source)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    ));
                }
                out.children.push(Node::Element(bbox));
            }
            "BoundingBox" => {
                let crs = child.attr("CRS").unwrap_or("").to_string();
                let is_crs84 = crs.eq_ignore_ascii_case("CRS:84");
                if is_crs84 && has_epsg_4326_box {
                    continue;
                }
                // 1.3.0 writes EPSG:4326 boxes latitude first; 1.1.1 is always x,y
                let swap = crs.eq_ignore_ascii_case("EPSG:4326");
                let value = |name: &str| child.attr(name).unwrap_or("").to_string();
                let mut bbox = Element::new("BoundingBox");
                bbox.attrs.push((
                    "SRS".to_string(),
                    if is_crs84 {
                        "EPSG:4326".to_string()
                    } else {
                        crs
                    },
                ));
                let order = if swap {
                    ["miny", "minx", "maxy", "maxx"]
                } else {
                    ["minx", "miny", "maxx", "maxy"]
                };
                for (attr, source) in ["minx", "miny", "maxx", "maxy"].into_iter().zip(order) {
                    bbox.attrs.push((attr.to_string(), value(source)));
                }
                let resolution = if swap {
                    [("resx", "resy"), ("resy", "resx")]
                } else {
                    [("resx", "resx"), ("resy", "resy")]
                };
                for (attr, source) in resolution {
                    if let Some(v) = child.attr(source) {
                        bbox.attrs.push((attr.to_string(), v.to_string()));
                    }
                }
                out.children.push(Node::Element(bbox));
            }
            "Dimension" => {
                dimensions_at.get_or_insert(out.children.len());
                let mut dimension = Element::new("Dimension");
                let mut extent = Element::new("Extent");
                for name in ["name", "units", "unitSymbol"] {
                    if let Some(v) = child.attr(name) {
                        dimension.attrs.push((name.to_string(), v.to_string()));
                    }
                }
                for name in [
                    "name",
                    "default",
                    "multipleValues",
                    "nearestValue",
                    "current",
                ] {
                    if let Some(v) = child.attr(name) {
                        extent.attrs.push((name.to_string(), v.to_string()));
                    }
                }
                let values = child.text();
                if !values.is_empty() {
                    extent.children.push(Node::Text(values));
                }
                dimensions.push(Node::Element(dimension));
                extents.push(Node::Element(extent));
            }
            _ => {
                if let Some(converted) = convert(child, "Layer") {
                    out.children.push(Node::Element(converted));
                }
            }
        }
    }

    // DTD: ... BoundingBox*, Dimension*, Extent*, Attribution?, ...
    if let Some(at) = dimensions_at {
        let tail = out.children.split_off(at);
        out.children.extend(dimensions);
        out.children.extend(extents);
        out.children.extend(tail);
    }
    out
}

// ============================================================================
// Service exceptions
// ============================================================================

/// What a WMS exception response says, attached to the response by
/// `handlers::common::wms_exception` so the WMS entry point can re-issue it in
/// the form the request asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmsExceptionInfo {
    pub code: String,
    pub message: String,
}

/// The exception code as WMS 1.1.1 names it. `InvalidCRS` is `InvalidSRS`
/// there; the codes 1.3.0 added (`InvalidPoint`, `OperationNotSupported`) and
/// the general ones are kept: the attribute is free text in the 1.1.1 DTD and
/// a code is more use to a client than none.
pub fn exception_code_111(code: &str) -> &str {
    match code {
        "InvalidCRS" => "InvalidSRS",
        other => other,
    }
}

/// A WMS 1.1.1 `ServiceExceptionReport` (valid against `exception_1_1_1.dtd`).
pub fn exception_xml_111(code: &str, message: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n{}\n<ServiceExceptionReport version=\"1.1.1\">\n<ServiceException code=\"{}\">{}</ServiceException>\n</ServiceExceptionReport>\n",
        EXCEPTION_DOCTYPE_111,
        xml_escape(exception_code_111(code)),
        xml_escape(message)
    )
}

/// Value of the `EXCEPTIONS` request parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionFormat {
    /// `XML` (1.3.0) / `application/vnd.ogc.se_xml` (1.1.1); the default
    Xml,
    /// `INIMAGE` / `application/vnd.ogc.se_inimage`: the message drawn into a map-sized image
    InImage,
    /// `BLANK` / `application/vnd.ogc.se_blank`: a map-sized image of the background colour
    Blank,
}

impl ExceptionFormat {
    /// Both versions' spellings are accepted whatever the request's VERSION;
    /// an absent or unknown value is the XML default.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("inimage" | "application/vnd.ogc.se_inimage") => ExceptionFormat::InImage,
            Some("blank" | "application/vnd.ogc.se_blank") => ExceptionFormat::Blank,
            _ => ExceptionFormat::Xml,
        }
    }
}

/// The map an image exception stands in for.
#[derive(Debug, Clone, PartialEq)]
pub struct ExceptionImage {
    pub width: u32,
    pub height: u32,
    /// `image/png`, `image/jpeg` or `image/webp`
    pub format: String,
    pub transparent: bool,
    pub bgcolor: Option<[u8; 3]>,
}

/// How the exceptions of one request are reported.
#[derive(Debug, Clone, PartialEq)]
pub struct ExceptionStyle {
    pub version: WmsVersion,
    pub format: ExceptionFormat,
    /// Set for a GetMap whose size and format are usable; image exceptions are
    /// only possible then.
    pub image: Option<ExceptionImage>,
}

impl ExceptionStyle {
    /// Re-issue `response` in this style if it is a WMS service exception
    /// (it carries [`WmsExceptionInfo`]); any other response is returned as is.
    ///
    /// - XML, 1.3.0: unchanged (`text/xml`, `ServiceExceptionReport` 1.3.0);
    /// - XML, 1.1.1: `application/vnd.ogc.se_xml` with the 1.1.1 DTD and codes;
    /// - INIMAGE / BLANK on a GetMap: an image in the requested format. A
    ///   client error becomes 200 (the image is the answer the client asked
    ///   for); a server error keeps its status and `Retry-After`, so overload
    ///   stays visible to proxies. Never cacheable.
    pub fn apply(&self, response: Response) -> Response {
        let Some(info) = response.extensions().get::<WmsExceptionInfo>().cloned() else {
            return response;
        };
        let status = response.status();
        let retry_after = response.headers().get(header::RETRY_AFTER).cloned();

        let image = match self.format {
            ExceptionFormat::Xml => None,
            ExceptionFormat::InImage => self
                .image
                .as_ref()
                .and_then(|map| encode_exception_image(map, Some(&info.message)).map(|i| (map, i))),
            ExceptionFormat::Blank => self
                .image
                .as_ref()
                .and_then(|map| encode_exception_image(map, None).map(|i| (map, i))),
        };

        let mut reissued = match image {
            Some((_, (bytes, content_type))) => {
                let status = if status.is_client_error() {
                    StatusCode::OK
                } else {
                    status
                };
                Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(bytes.into())
                    .unwrap()
            }
            None if self.version == WmsVersion::V1_1_1 => Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, EXCEPTION_MIME_111)
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .body(exception_xml_111(&info.code, &info.message).into())
                .unwrap(),
            None => return response,
        };
        if let Some(value) = retry_after {
            reissued.headers_mut().insert(header::RETRY_AFTER, value);
        }
        reissued.extensions_mut().insert(info);
        reissued
    }
}

/// Content type header value of a 1.1.1 capabilities response.
pub fn capabilities_content_type(version: WmsVersion) -> HeaderValue {
    HeaderValue::from_static(match version {
        WmsVersion::V1_1_1 => CAPABILITIES_MIME_111,
        WmsVersion::V1_3_0 => "text/xml",
    })
}

// ============================================================================
// Exception images
// ============================================================================

/// Largest image drawn for an exception, per side. A request whose size is not
/// usable never gets here (see `ExceptionStyle::image`).
const MAX_EXCEPTION_IMAGE_SIDE: u32 = 4096;

fn encode_exception_image(
    map: &ExceptionImage,
    message: Option<&str>,
) -> Option<(Vec<u8>, &'static str)> {
    if map.width == 0
        || map.height == 0
        || map.width > MAX_EXCEPTION_IMAGE_SIDE
        || map.height > MAX_EXCEPTION_IMAGE_SIDE
    {
        return None;
    }
    let image = draw_exception_image(map, message);
    let mut png: Vec<u8> = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(std::io::Cursor::new(&mut png));
    image.write_with_encoder(encoder).ok()?;
    Some(match map.format.as_str() {
        "image/jpeg" => match crate::handlers::common::convert_png_to_jpeg(&png) {
            Ok(jpeg) => (jpeg, "image/jpeg"),
            Err(_) => (png, "image/png"),
        },
        "image/webp" => match crate::handlers::common::convert_png_to_webp(&png) {
            Ok(webp) => (webp, "image/webp"),
            Err(_) => (png, "image/png"),
        },
        _ => (png, "image/png"),
    })
}

/// The background of the requested map (transparent, BGCOLOR or white), with
/// `message` written on it when given.
fn draw_exception_image(map: &ExceptionImage, message: Option<&str>) -> image::RgbaImage {
    let [r, g, b] = map.bgcolor.unwrap_or([255, 255, 255]);
    let background = if map.transparent {
        image::Rgba([r, g, b, 0])
    } else {
        image::Rgba([r, g, b, 255])
    };
    let mut image = image::RgbaImage::from_pixel(map.width, map.height, background);
    let Some(message) = message else {
        return image;
    };

    // Ink that shows on the background: dark on light, light on dark.
    let luminance = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
    let ink = if luminance >= 128_000 {
        image::Rgba([160, 0, 0, 255])
    } else {
        image::Rgba([255, 220, 220, 255])
    };

    const ADVANCE: u32 = 6;
    const LINE: u32 = 9;
    const MARGIN: u32 = 4;
    let columns = (map.width.saturating_sub(2 * MARGIN) / ADVANCE).max(1) as usize;
    let mut y = MARGIN;
    for line in wrap_text(message, columns) {
        if y + 7 > map.height {
            break;
        }
        let mut x = MARGIN;
        for c in line.chars() {
            if x + 5 > map.width {
                break;
            }
            let rows = glyph(c);
            for (row, bits) in rows.iter().enumerate() {
                for column in 0..5u32 {
                    if bits & (0b1_0000 >> column) != 0 {
                        image.put_pixel(x + column, y + row as u32, ink);
                    }
                }
            }
            x += ADVANCE;
        }
        y += LINE;
    }
    image
}

/// Break `text` into lines of at most `columns` characters, at spaces where
/// possible.
fn wrap_text(text: &str, columns: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut length = 0usize;
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        loop {
            let needed = word.len() + usize::from(length > 0);
            if length + needed <= columns {
                if length > 0 {
                    line.push(' ');
                }
                line.extend(word.iter());
                length += needed;
                break;
            }
            if length > 0 {
                lines.push(std::mem::take(&mut line));
                length = 0;
                continue;
            }
            // a word longer than a line
            let rest = word.split_off(columns.min(word.len()));
            lines.push(word.iter().collect());
            word = rest;
            if word.is_empty() {
                break;
            }
        }
    }
    if length > 0 {
        lines.push(line);
    }
    lines
}

/// 5x7 bitmap of a character (upper case only; unknown characters are a box).
fn glyph(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        ' ' => [0; 7],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x0C, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        ';' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '\'' | '`' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' | '[' | '{' | '<' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' | ']' | '}' | '>' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '\\' => [0x10, 0x08, 0x08, 0x04, 0x02, 0x02, 0x01],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '*' => [0x00, 0x15, 0x0E, 0x1F, 0x0E, 0x15, 0x00],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_130: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<WMS_Capabilities version="1.3.0" xmlns="http://www.opengis.net/wms" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/wms http://schemas.opengis.net/wms/1.3.0/capabilities_1_3_0.xsd">
  <Service>
    <Name>WMS</Name>
    <Title>Weather &amp; more</Title>
    <OnlineResource xlink:href="__BASE__/wms"/>
    <LayerLimit>10</LayerLimit>
    <MaxWidth>4096</MaxWidth>
    <MaxHeight>4096</MaxHeight>
  </Service>
  <Capability>
    <Request>
      <GetCapabilities>
        <Format>text/xml</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="__BASE__/wms?"/></Get></HTTP></DCPType>
      </GetCapabilities>
      <GetMap>
        <Format>image/png</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="__BASE__/wms?"/></Get></HTTP></DCPType>
      </GetMap>
    </Request>
    <Exception><Format>XML</Format><Format>INIMAGE</Format><Format>BLANK</Format></Exception>
    <Layer>
      <Title>Root</Title>
      <CRS>EPSG:4326</CRS>
      <CRS>EPSG:3857</CRS>
      <CRS>CRS:84</CRS>
      <Layer queryable="1"><Name>gfs_TMP</Name><Title>GFS - Temp &lt;2 m&gt;</Title><CRS>EPSG:4326</CRS><EX_GeographicBoundingBox><westBoundLongitude>-180</westBoundLongitude><eastBoundLongitude>180</eastBoundLongitude><southBoundLatitude>-90</southBoundLatitude><northBoundLatitude>90</northBoundLatitude></EX_GeographicBoundingBox><BoundingBox CRS="CRS:84" minx="-180" miny="-90" maxx="180" maxy="90"/><BoundingBox CRS="EPSG:4326" minx="-90" miny="-180" maxx="90" maxy="180"/><BoundingBox CRS="EPSG:3857" minx="-20037508" miny="-20048966" maxx="20037508" maxy="20048966"/><Dimension name="RUN" units="ISO8601" default="2026-12-01T00:00:00Z">2026-12-01T00:00:00Z,2026-11-30T18:00:00Z</Dimension><Dimension name="FORECAST" units="hours" default="0 hours">0,3,6</Dimension><Style><Name>temperature</Name><Title>Temperature</Title></Style><MinScaleDenominator>1</MinScaleDenominator></Layer>
    </Layer>
  </Capability>
</WMS_Capabilities>"#;

    #[test]
    fn the_111_document_has_the_111_vocabulary() {
        let xml = capabilities_130_to_111(SAMPLE_130).unwrap();
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n<!DOCTYPE WMT_MS_Capabilities SYSTEM \"http://schemas.opengis.net/wms/1.1.1/WMS_MS_Capabilities.dtd\">\n<WMT_MS_Capabilities version=\"1.1.1\">"), "{xml}");
        assert!(xml.trim_end().ends_with("</WMT_MS_Capabilities>"));
        for absent in [
            "WMS_Capabilities",
            "xmlns=",
            "xsi:",
            "<CRS>",
            "CRS=",
            "CRS:84",
            "EX_GeographicBoundingBox",
            "LayerLimit",
            "MaxWidth",
            "MaxHeight",
            "ScaleDenominator",
            "<Format>XML</Format>",
            "<Format>text/xml</Format>",
            "1.3.0",
        ] {
            assert!(!xml.contains(absent), "{absent} in {xml}");
        }
        assert!(xml.contains("<Name>OGC:WMS</Name>"));
        assert!(xml.contains("<Title>Weather &amp; more</Title>"));
        assert!(xml.contains("<Title>GFS - Temp &lt;2 m&gt;</Title>"));
        assert!(xml.contains("<Format>application/vnd.ogc.wms_xml</Format>"));
        assert!(xml.contains("<Format>application/vnd.ogc.se_xml</Format>"));
        assert!(xml.contains("<Format>application/vnd.ogc.se_inimage</Format>"));
        assert!(xml.contains("<Format>application/vnd.ogc.se_blank</Format>"));
        assert!(xml.contains(r#"<OnlineResource xmlns:xlink="http://www.w3.org/1999/xlink" xlink:type="simple" xlink:href="__BASE__/wms?"/>"#));
        assert!(xml.contains("<SRS>EPSG:4326</SRS>"));
        assert!(xml.contains("<SRS>EPSG:3857</SRS>"));
        assert!(xml.contains(r#"<LatLonBoundingBox minx="-180" miny="-90" maxx="180" maxy="90"/>"#));
        // x,y order in 1.1.1: the lat,lon box of 1.3.0 is turned round
        assert!(xml.contains(
            r#"<BoundingBox SRS="EPSG:4326" minx="-180" miny="-90" maxx="180" maxy="90"/>"#
        ));
        assert!(xml.contains(r#"<BoundingBox SRS="EPSG:3857" minx="-20037508" miny="-20048966" maxx="20037508" maxy="20048966"/>"#));
        assert_eq!(
            xml.matches("<BoundingBox ").count(),
            2,
            "the CRS:84 box is folded"
        );
        // dimensions: declarations first, then the extents with the values
        let run = xml
            .find(r#"<Dimension name="RUN" units="ISO8601"/>"#)
            .unwrap();
        let forecast = xml
            .find(r#"<Dimension name="FORECAST" units="hours"/>"#)
            .unwrap();
        let run_extent = xml
            .find(r#"<Extent name="RUN" default="2026-12-01T00:00:00Z">2026-12-01T00:00:00Z,2026-11-30T18:00:00Z</Extent>"#)
            .unwrap();
        let forecast_extent = xml
            .find(r#"<Extent name="FORECAST" default="0 hours">0,3,6</Extent>"#)
            .unwrap();
        let style = xml.find("<Style>").unwrap();
        assert!(run < forecast && forecast < run_extent && run_extent < forecast_extent);
        assert!(forecast_extent < style);
        assert!(xml.contains(r#"<Layer queryable="1">"#));
    }

    #[test]
    fn a_document_that_is_not_130_capabilities_is_an_error_not_a_guess() {
        assert!(capabilities_130_to_111("<Foo/>").is_err());
        assert!(capabilities_130_to_111("<WMS_Capabilities><Service>").is_err());
        assert!(capabilities_130_to_111("").is_err());
    }

    #[test]
    fn exceptions_in_111_form() {
        let xml = exception_xml_111("InvalidCRS", "CRS 'EPSG:<1>' is not supported");
        assert!(xml.contains(r#"<!DOCTYPE ServiceExceptionReport SYSTEM "http://schemas.opengis.net/wms/1.1.1/exception_1_1_1.dtd">"#));
        assert!(xml.contains(r#"<ServiceExceptionReport version="1.1.1">"#));
        assert!(xml.contains(r#"<ServiceException code="InvalidSRS">CRS &apos;EPSG:&lt;1&gt;&apos; is not supported</ServiceException>"#), "{xml}");
        assert!(!xml.contains("xmlns"));
        assert_eq!(exception_code_111("LayerNotDefined"), "LayerNotDefined");
        assert_eq!(exception_code_111("InvalidPoint"), "InvalidPoint");
    }

    #[test]
    fn exceptions_parameter_accepts_both_versions_spellings() {
        use ExceptionFormat::*;
        for (value, expected) in [
            (None, Xml),
            (Some("XML"), Xml),
            (Some("application/vnd.ogc.se_xml"), Xml),
            (Some("INIMAGE"), InImage),
            (Some("application/vnd.ogc.se_inimage"), InImage),
            (Some("Application/VND.OGC.SE_INIMAGE"), InImage),
            (Some("BLANK"), Blank),
            (Some("application/vnd.ogc.se_blank"), Blank),
            (Some("nonsense"), Xml),
            (Some(""), Xml),
        ] {
            assert_eq!(ExceptionFormat::parse(value), expected, "{value:?}");
        }
    }

    fn exception_response(code: &str, message: &str, status: StatusCode) -> Response {
        crate::handlers::common::wms_exception(code, message, status)
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), 1 << 24)
            .await
            .unwrap()
            .to_vec()
    }

    fn style(version: WmsVersion, format: ExceptionFormat, image: bool) -> ExceptionStyle {
        ExceptionStyle {
            version,
            format,
            image: image.then(|| ExceptionImage {
                width: 200,
                height: 100,
                format: "image/png".to_string(),
                transparent: false,
                bgcolor: None,
            }),
        }
    }

    #[tokio::test]
    async fn a_111_request_gets_the_111_exception_report() {
        let original = exception_response("InvalidCRS", "no such CRS", StatusCode::BAD_REQUEST);
        let response = style(WmsVersion::V1_1_1, ExceptionFormat::Xml, false).apply(original);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/vnd.ogc.se_xml"
        );
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(
            text.contains(r#"<ServiceException code="InvalidSRS">no such CRS</ServiceException>"#)
        );
        assert!(text.contains(r#"version="1.1.1""#) && !text.contains("1.3.0"));

        // 1.3.0: untouched
        let original = exception_response("InvalidCRS", "no such CRS", StatusCode::BAD_REQUEST);
        let response = style(WmsVersion::V1_3_0, ExceptionFormat::Xml, true).apply(original);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/xml"
        );
        let text = String::from_utf8(body(response).await).unwrap();
        assert!(text.contains(r#"code="InvalidCRS""#) && text.contains(r#"version="1.3.0""#));

        // a response that is not an exception is never touched
        let ok = Response::builder()
            .header(header::CONTENT_TYPE, "image/png")
            .body(axum::body::Body::from("png"))
            .unwrap();
        let response = style(WmsVersion::V1_1_1, ExceptionFormat::Blank, true).apply(ok);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(body(response).await, b"png");
    }

    #[tokio::test]
    async fn image_exceptions_are_map_sized_images() {
        for version in [WmsVersion::V1_1_1, WmsVersion::V1_3_0] {
            let original = exception_response(
                "LayerNotDefined",
                "Layer 'x' is not defined.",
                StatusCode::BAD_REQUEST,
            );
            let blank = style(version, ExceptionFormat::Blank, true).apply(original);
            assert_eq!(blank.status(), StatusCode::OK);
            assert_eq!(
                blank.headers().get(header::CONTENT_TYPE).unwrap(),
                "image/png"
            );
            assert_eq!(
                blank.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            let image = image::load_from_memory(&body(blank).await)
                .unwrap()
                .to_rgba8();
            assert_eq!(image.dimensions(), (200, 100));
            assert!(image.pixels().all(|p| p.0 == [255, 255, 255, 255]));

            let original = exception_response(
                "LayerNotDefined",
                "Layer 'x' is not defined.",
                StatusCode::BAD_REQUEST,
            );
            let drawn = style(version, ExceptionFormat::InImage, true).apply(original);
            assert_eq!(drawn.status(), StatusCode::OK);
            let image = image::load_from_memory(&body(drawn).await)
                .unwrap()
                .to_rgba8();
            assert_eq!(image.dimensions(), (200, 100));
            let inked = image
                .pixels()
                .filter(|p| p.0 != [255, 255, 255, 255])
                .count();
            assert!(inked > 50, "the message is drawn ({inked} pixels)");
        }

        // overload stays visible: 503 and Retry-After survive
        let mut busy =
            exception_response("NoApplicableCode", "busy", StatusCode::SERVICE_UNAVAILABLE);
        busy.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        let response = style(WmsVersion::V1_1_1, ExceptionFormat::Blank, true).apply(busy);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");

        // no usable map size (not a GetMap, bad WIDTH): the XML report
        let original =
            exception_response("InvalidParameterValue", "WIDTH", StatusCode::BAD_REQUEST);
        let response = style(WmsVersion::V1_1_1, ExceptionFormat::InImage, false).apply(original);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/vnd.ogc.se_xml"
        );
    }

    #[test]
    fn blank_honours_transparent_and_bgcolor() {
        let map = |transparent, bgcolor| ExceptionImage {
            width: 4,
            height: 3,
            format: "image/png".to_string(),
            transparent,
            bgcolor,
        };
        let opaque = draw_exception_image(&map(false, Some([10, 20, 30])), None);
        assert!(opaque.pixels().all(|p| p.0 == [10, 20, 30, 255]));
        let clear = draw_exception_image(&map(true, None), None);
        assert!(clear.pixels().all(|p| p.0[3] == 0));
        // a tiny image with a message does not panic
        let _ = draw_exception_image(
            &map(false, None),
            Some("LayerNotDefined: a very long message"),
        );
        let one = ExceptionImage {
            width: 1,
            height: 1,
            ..map(false, None)
        };
        let _ = draw_exception_image(&one, Some("x"));
    }

    #[test]
    fn text_is_wrapped_to_the_image_width() {
        assert_eq!(wrap_text("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap_text("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap_text("a abcdefgh b", 4), vec!["a", "abcd", "efgh", "b"]);
        assert!(wrap_text("", 10).is_empty());
        assert!(wrap_text("x y", 1).iter().all(|l| l.chars().count() <= 1));
    }
}
