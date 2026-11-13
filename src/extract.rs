//! Extracts JSON embedded in HTML pages: Next.js `__NEXT_DATA__`, schema.org
//! JSON-LD blocks, or the text of any element chosen with a CSS selector.
//!
//! Uses lol_html, a streaming parser that matches selectors without building a
//! DOM, so memory stays proportional to the extracted text.

use crate::html_text::decode_entities;
use lol_html::html_content::{Element, TextChunk, TextType};
use lol_html::{AsciiCompatibleEncoding, ElementContentHandlers, HtmlRewriter, MemorySettings, Selector, Settings};
use serde_json::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

/// Longest accepted CSS selector, in bytes.
pub const MAX_SELECTOR_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub enum Extract {
    /// `<script id="__NEXT_DATA__">`
    NextData,
    /// Every `<script type="application/ld+json">`, as one array.
    JsonLd,
    /// The first element matching a CSS selector.
    Selector(String),
}

impl Extract {
    pub fn parse(text: &str) -> Result<Extract, String> {
        match text {
            "next_data" => Ok(Extract::NextData),
            "json_ld" => Ok(Extract::JsonLd),
            _ => match text.strip_prefix("script:") {
                Some(selector) => {
                    let selector = selector.trim();
                    if selector.is_empty() || selector.len() > MAX_SELECTOR_BYTES {
                        return Err(format!(
                            "\"extract\" selector must be 1 to {MAX_SELECTOR_BYTES} bytes, as in \"script:#__NUXT_DATA__\""
                        ));
                    }
                    selector
                        .parse::<Selector>()
                        .map_err(|e| format!("invalid CSS selector {selector:?} in \"extract\": {e}"))?;
                    Ok(Extract::Selector(selector.to_owned()))
                }
                None => Err("\"extract\" must be \"next_data\", \"json_ld\" or \"script:<css selector>\"".into()),
            },
        }
    }
}

/// Extracted JSON, plus notes for the caller (e.g. skipped invalid blocks).
#[derive(Debug)]
pub struct Extracted {
    pub value: Value,
    pub notes: Vec<String>,
}

/// One captured element's text.
#[derive(Default)]
struct Capture {
    text: String,
    /// Whether the text may contain entities (any element other than <script>/<style>...).
    has_entities: bool,
    open: bool,
}

impl Capture {
    fn into_text(self) -> String {
        if self.has_entities { decode_entities(&self.text) } else { self.text }
    }
}

type Captures = Rc<RefCell<Vec<Capture>>>;

/// Captures the text of elements matching `selector`; `accept` decides per element.
/// With `first_only`, captures stop after the first accepted element.
fn capture(html: &str, selector: &str, first_only: bool, accept: fn(&Element) -> bool) -> Result<Vec<String>, String> {
    let selector: Selector = selector.parse().map_err(|e| format!("invalid CSS selector {selector:?}: {e}"))?;
    let captures: Captures = Rc::default();

    let on_element = {
        let captures = captures.clone();
        move |el: &mut Element<'_, '_>| {
            {
                let list = captures.borrow();
                if (first_only && !list.is_empty()) || list.last().is_some_and(|c| c.open) || !accept(el) {
                    return Ok(());
                }
            }
            captures.borrow_mut().push(Capture { open: true, ..Capture::default() });
            if let Some(handlers) = el.end_tag_handlers() {
                let captures = captures.clone();
                handlers.push(Box::new(move |_end| {
                    if let Some(last) = captures.borrow_mut().last_mut() {
                        last.open = false;
                    }
                    Ok(())
                }));
            } else if let Some(last) = captures.borrow_mut().last_mut() {
                last.open = false; // void or self-closing element: no content
            }
            Ok(())
        }
    };
    let on_text = {
        let captures = captures.clone();
        move |chunk: &mut TextChunk<'_>| {
            if let Some(last) = captures.borrow_mut().last_mut().filter(|c| c.open) {
                last.text.push_str(chunk.as_str());
                if matches!(chunk.text_type(), TextType::Data | TextType::RCData) {
                    last.has_entities = true;
                }
            }
            Ok(())
        }
    };

    let settings = Settings::new()
        .append_element_content_handler((
            Cow::Owned(selector),
            ElementContentHandlers::default().element(on_element).text(on_text),
        ))
        .with_memory_settings(MemorySettings::new().with_max_allowed_memory_usage(16 << 20))
        .with_adjust_charset_on_meta_tag(false)
        .with_encoding(AsciiCompatibleEncoding::utf_8());
    let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
    let parsed = rewriter.write(html.as_bytes()).and_then(|()| rewriter.end());
    parsed.map_err(|e| format!("cannot parse the HTML: {e}"))?;
    let captures = Rc::try_unwrap(captures).map_err(|_| "internal error: parser still running".to_owned())?;
    Ok(captures.into_inner().into_iter().map(Capture::into_text).collect())
}

/// Removes wrappers some sites put around inline JSON: `<!-- -->` and `<![CDATA[ ]]>`.
fn unwrap_json(text: &str) -> &str {
    let mut text = text.trim();
    loop {
        let before = text;
        for (open, close) in [("<!--", "-->"), ("<![CDATA[", "]]>"), ("//<![CDATA[", "//]]>")] {
            if let Some(inner) = text.strip_prefix(open) {
                text = inner.strip_suffix(close).unwrap_or(inner).trim();
            }
        }
        if text == before {
            return text;
        }
    }
}

fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(unwrap_json(text)).map_err(|e| e.to_string())
}

fn describe(extract: &Extract) -> String {
    match extract {
        Extract::NextData => "<script id=\"__NEXT_DATA__\">".to_owned(),
        Extract::JsonLd => "<script type=\"application/ld+json\">".to_owned(),
        Extract::Selector(selector) => format!("element matching {selector:?}"),
    }
}

fn is_json_ld(el: &Element) -> bool {
    el.get_attribute("type").is_some_and(|t| {
        let media = t.split(';').next().unwrap_or("").trim();
        media.eq_ignore_ascii_case("application/ld+json")
    })
}

/// Extracts JSON from an HTML document.
pub fn extract(html: &str, extract: &Extract) -> Result<Extracted, String> {
    match extract {
        Extract::NextData | Extract::Selector(_) => {
            let selector = match extract {
                Extract::Selector(selector) => selector.as_str(),
                _ => "script#__NEXT_DATA__",
            };
            let texts = capture(html, selector, true, |_| true)?;
            let Some(text) = texts.into_iter().next() else {
                let hint = match extract {
                    Extract::NextData => {
                        " (the page may not be a Next.js \"pages\" router site; try extract=\"json_ld\" or format=\"text\")"
                    }
                    _ => "",
                };
                return Err(format!("not found: the page has no {}{hint}", describe(extract)));
            };
            if text.trim().is_empty() {
                return Err(format!("the {} is empty", describe(extract)));
            }
            let value =
                parse_json(&text).map_err(|e| format!("the {} does not contain valid JSON: {e}", describe(extract)))?;
            Ok(Extracted { value, notes: Vec::new() })
        }
        Extract::JsonLd => {
            let texts = capture(html, "script[type]", false, is_json_ld)?;
            if texts.is_empty() {
                return Err(format!("not found: the page has no {}", describe(extract)));
            }
            let total = texts.len();
            let mut values = Vec::new();
            let mut first_error = None;
            for text in &texts {
                match parse_json(text) {
                    Ok(value) => values.push(value),
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            let invalid = total - values.len();
            if values.is_empty() {
                let error = first_error.unwrap_or_default();
                return Err(format!("none of the {total} JSON-LD blocks contains valid JSON (first error: {error})"));
            }
            let mut notes = Vec::new();
            if invalid > 0 {
                let error = first_error.unwrap_or_default();
                notes.push(format!("skipped {invalid} of {total} JSON-LD blocks that are not valid JSON ({error})"));
            }
            Ok(Extracted { value: Value::Array(values), notes })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NEXT_DATA: &str = include_str!("../tests/fixtures/next_data.html");
    const JSON_LD: &str = include_str!("../tests/fixtures/json_ld.html");
    const NUXT: &str = include_str!("../tests/fixtures/nuxt.html");
    const PLAIN: &str = include_str!("../tests/fixtures/plain.html");

    fn ok(html: &str, how: &str) -> Extracted {
        extract(html, &Extract::parse(how).unwrap()).unwrap()
    }

    fn err(html: &str, how: &str) -> String {
        extract(html, &Extract::parse(how).unwrap()).unwrap_err()
    }

    #[test]
    fn parses_extract_argument() {
        assert_eq!(Extract::parse("next_data"), Ok(Extract::NextData));
        assert_eq!(Extract::parse("json_ld"), Ok(Extract::JsonLd));
        assert_eq!(Extract::parse("script: #x "), Ok(Extract::Selector("#x".into())));
        assert!(Extract::parse("nextdata").unwrap_err().contains("must be"));
        assert!(Extract::parse("script:").unwrap_err().contains("1 to"));
        assert!(Extract::parse("script:[[[").unwrap_err().contains("invalid CSS selector"));
        assert!(Extract::parse(&format!("script:{}", "a ".repeat(200))).unwrap_err().contains("1 to"));
    }

    #[test]
    fn extracts_next_data() {
        let data = ok(NEXT_DATA, "next_data").value;
        assert_eq!(data["page"], "/gigs");
        let gigs = &data["props"]["pageProps"]["initialState"]["gigs"];
        assert_eq!(gigs["gigs"].as_array().unwrap().len(), 4);
        // Script content is raw text: "&amp;" stays as written, "</" escapes are JSON's business.
        assert_eq!(gigs["gigs"][0]["description_en"]["title"], "Cloud & Platform Engineer");
        assert_eq!(gigs["gigs"][1]["description_fi"]["byline"], "<div>Ohjelmistotestaaja &amp; QA</div>");
    }

    #[test]
    fn extracts_json_ld_blocks_as_one_array() {
        let extracted = ok(JSON_LD, "json_ld");
        let blocks = extracted.value.as_array().unwrap();
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0]["@type"], "Organization");
        assert_eq!(blocks[1]["@type"], "JobPosting");
        assert_eq!(blocks[1]["title"], "Backend Developer");
        assert_eq!(blocks[2]["@graph"][0]["@type"], "JobPosting"); // was wrapped in CDATA
        assert_eq!(extracted.notes.len(), 1);
        assert!(extracted.notes[0].contains("skipped 1 of 4"), "{:?}", extracted.notes);
    }

    #[test]
    fn extracts_by_selector() {
        let data = ok(NUXT, "script:#__NUXT_DATA__").value;
        assert_eq!(data[0], json!(["ShallowReactive", 1]));
        // Non-script elements have their entities decoded.
        let data = ok(NUXT, "script:div[data-state]").value;
        assert_eq!(data, json!({"user": "a&b", "items": [1, 2]}));
        assert_eq!(ok(NUXT, "script:script[type=\"application/json\"]").value, json!({"first": true}));
    }

    #[test]
    fn reports_missing_and_invalid_targets() {
        let e = err(PLAIN, "next_data");
        assert!(e.starts_with("not found: the page has no <script id=\"__NEXT_DATA__\">"), "{e}");
        assert!(err(PLAIN, "json_ld").starts_with("not found"));
        assert!(err(PLAIN, "script:#__NUXT_DATA__").starts_with("not found"));
        let e = err(NUXT, "script:#broken");
        assert!(e.contains("does not contain valid JSON"), "{e}");
        assert!(err(NUXT, "script:#empty").contains("is empty"));
        let e = err("<script type=\"application/ld+json\">{oops</script>", "json_ld");
        assert!(e.contains("none of the 1 JSON-LD blocks"), "{e}");
    }

    #[test]
    fn handles_truncated_and_hostile_html() {
        // Unterminated script: the text up to the end of input is used.
        assert_eq!(ok("<script id=__NEXT_DATA__>{\"a\":1}", "next_data").value, json!({"a": 1}));
        let deep = format!("{}<script id=__NEXT_DATA__>[1]</script>", "<div>".repeat(100_000));
        assert_eq!(ok(&deep, "next_data").value, json!([1]));
        let nested = format!("<script id=__NEXT_DATA__>{}</script>", "[".repeat(10_000));
        assert!(err(&nested, "next_data").contains("recursion limit"));
    }
}
