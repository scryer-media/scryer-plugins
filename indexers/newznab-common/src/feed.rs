//! Reads one feed page a row at a time, in either format.
//!
//! A page is read twice: [`FeedPage`] proves it sound to its last byte, holding
//! one item at a time and building no row, and [`FeedPage::rows`] then builds
//! each row as it is asked for. A feed can turn out to be cut short at its last
//! byte, and none of such a page's rows belong to the search, so no row leaves
//! before the first reading is over. Peak memory for a page is its body plus
//! one item.

use std::fmt;

use quick_xml::NsReader;
use quick_xml::errors::{IllFormedError, SyntaxError};
use quick_xml::events::BytesStart;
use scryer_plugin_pdk::json::lazy::{Document, ElementIter, ElementsOr};
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::error::Category;

use super::*;

/// What is wrong with a feed page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FeedFault {
    /// The body is an HTML page, or neither of the two feed formats.
    WrongFormat,
    /// The outermost element is not `rss`, or the JSON answer has no channel.
    WrongRoot,
    /// The body opens with `<rss` and has no `</rss>`.
    LeftOpen,
    /// The XML ends without an `rss` and a `channel` both opened and closed.
    Incomplete,
    /// The body ends inside a tag, a string or another construct of its format.
    CutInside,
    /// The body breaks the rules of its format, or a value has the wrong shape.
    Malformed,
}

impl From<FeedFault> for IndexerSearchInvalidResponseKind {
    fn from(fault: FeedFault) -> Self {
        match fault {
            FeedFault::WrongFormat => Self::UnexpectedContentType,
            FeedFault::WrongRoot => Self::InvalidRoot,
            FeedFault::LeftOpen => Self::TruncatedBody,
            FeedFault::Incomplete | FeedFault::CutInside | FeedFault::Malformed => {
                Self::MalformedBody
            }
        }
    }
}

/// Why a feed page cannot be used.
#[derive(Debug)]
pub(super) struct FeedParseFailure {
    pub(super) fault: FeedFault,
    pub(super) message: String,
}

impl FeedParseFailure {
    fn new(fault: FeedFault, message: impl Into<String>) -> Self {
        Self {
            fault,
            message: message.into(),
        }
    }

    fn xml(error: quick_xml::Error) -> Self {
        let fault = match &error {
            quick_xml::Error::Syntax(
                SyntaxError::UnclosedPI
                | SyntaxError::UnclosedXmlDecl
                | SyntaxError::UnclosedComment
                | SyntaxError::UnclosedDoctype
                | SyntaxError::UnclosedCData
                | SyntaxError::UnclosedTag
                | SyntaxError::UnclosedSingleQuotedAttributeValue
                | SyntaxError::UnclosedDoubleQuotedAttributeValue,
            )
            | quick_xml::Error::IllFormed(IllFormedError::MissingEndTag(_)) => FeedFault::CutInside,
            quick_xml::Error::Syntax(SyntaxError::InvalidBangMarkup)
            | quick_xml::Error::IllFormed(_)
            | quick_xml::Error::Io(_)
            | quick_xml::Error::InvalidAttr(_)
            | quick_xml::Error::Encoding(_)
            | quick_xml::Error::Escape(_)
            | quick_xml::Error::Namespace(_) => FeedFault::Malformed,
        };
        Self::new(fault, format!("invalid Newznab XML feed: {error}"))
    }

    fn json(error: serde_json::Error) -> Self {
        let fault = match error.classify() {
            Category::Eof => FeedFault::CutInside,
            Category::Io | Category::Syntax | Category::Data => FeedFault::Malformed,
        };
        Self::new(fault, format!("invalid Newznab JSON feed: {error}"))
    }

    /// This failure of an XML `body`, which being left open explains better
    /// than anything but a wrong root.
    fn of_xml_body(mut self, body: &str) -> Self {
        if self.fault != FeedFault::WrongRoot
            && body.trim_start().starts_with("<rss")
            && !body.contains("</rss>")
        {
            self.fault = FeedFault::LeftOpen;
        }
        self
    }

    pub(super) fn kind(&self) -> IndexerSearchInvalidResponseKind {
        self.fault.into()
    }

    pub(super) fn into_error(self) -> Error {
        plugin_error(
            codes::INVALID_RESPONSE,
            "the indexer answered with a feed that could not be read",
        )
        .debug(self.message)
        .into_error()
    }
}

/// One sound page of a feed, held as its body.
pub(super) struct FeedPage<'a> {
    body: Body<'a>,
    limit: usize,
    extract_fn: MetadataExtractor,
    pub(super) limits: ApiLimits,
    /// Items the feed listed, counting those that make no row.
    pub(super) item_count: usize,
}

enum Body<'a> {
    Xml(&'a str),
    Json(Document<'a>),
}

impl<'a> FeedPage<'a> {
    /// Proves the page and reads what stands beside its items. At most `limit`
    /// rows are built from it.
    pub(super) fn read(
        body: &'a str,
        is_xml: bool,
        limit: usize,
        extract_fn: MetadataExtractor,
    ) -> Result<Self, FeedParseFailure> {
        let trimmed = body.trim_start();
        if trimmed.starts_with("<!DOCTYPE html")
            || trimmed.starts_with("<html")
            || (!is_xml && !trimmed.starts_with('{'))
        {
            return Err(FeedParseFailure::new(
                FeedFault::WrongFormat,
                "Newznab endpoint returned an incompatible response format",
            ));
        }

        if is_xml {
            Self::xml(body, limit, extract_fn)
        } else {
            Self::json(body, limit, extract_fn)
        }
    }

    pub(super) fn xml(
        body: &'a str,
        limit: usize,
        extract_fn: MetadataExtractor,
    ) -> Result<Self, FeedParseFailure> {
        let mut items = XmlItems::new(body);
        let mut item_count = 0;
        while items
            .next_item()
            .map_err(|failure| failure.of_xml_body(body))?
            .is_some()
        {
            item_count += 1;
        }
        Ok(Self {
            body: Body::Xml(body),
            limit,
            extract_fn,
            limits: items.limits,
            item_count,
        })
    }

    pub(super) fn json(
        body: &'a str,
        limit: usize,
        extract_fn: MetadataExtractor,
    ) -> Result<Self, FeedParseFailure> {
        let answer: NewznabJsonResponse =
            serde_json::from_str(body).map_err(FeedParseFailure::json)?;
        let limits = answer
            .limits
            .map(|limits| {
                let attrs = limits.attributes.unwrap_or_default();
                ApiLimits {
                    api_current: attrs.api_current.and_then(|v| v.parse().ok()),
                    api_max: attrs.api_max.and_then(|v| v.parse().ok()),
                    grab_current: attrs.grab_current.and_then(|v| v.parse().ok()),
                    grab_max: attrs.grab_max.and_then(|v| v.parse().ok()),
                }
            })
            .unwrap_or_default();
        let channel = answer.channel.ok_or_else(|| {
            FeedParseFailure::new(
                FeedFault::WrongRoot,
                "invalid Newznab JSON feed: missing channel root",
            )
        })?;
        Ok(Self {
            body: Body::Json(Document::from_text(body)),
            limit,
            extract_fn,
            limits,
            item_count: channel.item.map_or(0, |items| items.count),
        })
    }

    /// The page's rows in the feed's order, each built when it is asked for.
    pub(super) fn rows(&self) -> Result<FeedRows<'_>, FeedParseFailure> {
        let items = match &self.body {
            Body::Xml(body) => FeedItems::Xml(Box::new(XmlItems::new(body))),
            Body::Json(document) => {
                let answer: JsonItemsAnswer<'_> = document.read().map_err(refused_row)?;
                match answer.channel.and_then(|channel| channel.item) {
                    Some(ElementsOr::Array(items)) => {
                        FeedItems::Json(document, items.iter().take(self.limit))
                    }
                    Some(ElementsOr::Object(item)) if self.limit > 0 => {
                        FeedItems::One(Some(Box::new(item)))
                    }
                    _ => FeedItems::One(None),
                }
            }
        };
        Ok(FeedRows {
            items,
            left: self.limit,
            extract_fn: self.extract_fn,
        })
    }
}

/// The failure of a row the lazy reader refuses in a page that was proved.
fn refused_row(error: impl fmt::Display) -> FeedParseFailure {
    FeedParseFailure::new(
        FeedFault::Malformed,
        format!("invalid Newznab JSON feed: {error}"),
    )
}

/// Iterates the rows of a [`FeedPage`].
pub(super) struct FeedRows<'a> {
    items: FeedItems<'a>,
    left: usize,
    extract_fn: MetadataExtractor,
}

enum FeedItems<'a> {
    Xml(Box<XmlItems<'a>>),
    Json(
        &'a Document<'a>,
        std::iter::Take<ElementIter<'a, NewznabJsonItem>>,
    ),
    One(Option<Box<NewznabJsonItem>>),
}

impl Iterator for FeedRows<'_> {
    type Item = Result<SearchResult, FeedParseFailure>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.left > 0 {
            let item = match &mut self.items {
                FeedItems::Xml(items) => match items.next_item() {
                    Ok(item) => item,
                    Err(failure) => {
                        self.left = 0;
                        return Some(Err(failure));
                    }
                },
                FeedItems::Json(document, items) => match items.next() {
                    Some(Ok(item)) => Some(item.into()),
                    Some(Err(_)) => {
                        self.left = 0;
                        return Some(Err(refused_row(document.refusal::<JsonItemsAnswer<'_>>())));
                    }
                    None => None,
                },
                FeedItems::One(item) => item.take().map(|item| (*item).into()),
            }?;
            if let Some(row) = item.into_row(self.extract_fn) {
                self.left -= 1;
                return Some(Ok(row));
            }
        }
        None
    }
}

/// What a feed says of one release, before a provider's extractor reads it.
#[derive(Default)]
struct FeedItem {
    title: Option<String>,
    guid: Option<String>,
    link: Option<String>,
    comments: Option<String>,
    pub_date: Option<String>,
    download_url: Option<String>,
    size_bytes: Option<i64>,
    enclosure_type: Option<String>,
    /// The attributes as the extractors take them.
    pairs: Vec<(String, String)>,
    /// The attributes as the indexer sent them.
    attributes: Vec<PluginReleaseAttribute>,
}

impl FeedItem {
    fn push_category(&mut self, value: String) {
        self.attributes.push(PluginReleaseAttribute {
            origin: PluginReleaseAttributeOrigin::Element,
            namespace: None,
            namespace_uri: None,
            name: "category".to_owned(),
            value,
        });
    }

    /// The row of a release, or `None` for an item without a title.
    fn into_row(self, extract_fn: MetadataExtractor) -> Option<SearchResult> {
        let title = self.title?;
        let (languages, grabs, extra) = extract_fn(&self.pairs);

        let mut result = SearchResult {
            title,
            attributes: self.attributes,
            link: self.link,
            download_url: self.download_url,
            size_bytes: self.size_bytes,
            published_at: self.pub_date,
            grabs,
            languages,
            thumbs_up: extra
                .get("thumbs_up")
                .and_then(|value| value.as_i64())
                .map(|value| value as i32),
            thumbs_down: extra
                .get("thumbs_down")
                .and_then(|value| value.as_i64())
                .map(|value| value as i32),
            subtitles: extra
                .get("subtitles")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default(),
            password_hint: password_hint_from_extra(&extra),
            protected: protected_from_extra(&extra),
            provider_extra: extra,
            guid: self.guid,
            info_url: self
                .comments
                .as_ref()
                .map(|c| c.split('#').next().unwrap_or(c).trim().to_string())
                .filter(|s| !s.is_empty()),
            ..SearchResult::default()
        };

        // Standard attributes: usenetdate, prematch, nuked, response ids.
        let mut usenet_date = None;
        apply_standard_attrs(&self.pairs, &mut result, &mut usenet_date);
        apply_provider_extra_fields(&mut result);

        // Prefer usenetdate over pubDate.
        if usenet_date.is_some() {
            result.published_at = usenet_date;
        }

        // An enclosure that is not an NZB is kept as metadata.
        if let Some(mime) = self.enclosure_type {
            if mime != "application/x-nzb" {
                result
                    .provider_extra
                    .insert("enclosure_type".to_string(), mime.into());
            }
        }

        Some(result)
    }
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

/// Reads the items of an RSS feed one at a time.
struct XmlItems<'a> {
    reader: NsReader<&'a [u8]>,
    /// API counters seen so far: they may stand after the items.
    limits: ApiLimits,
    saw_rss_root: bool,
    saw_channel: bool,
    saw_rss_end: bool,
    saw_channel_end: bool,
}

impl<'a> XmlItems<'a> {
    // Text is not trimmed per event: an element's content arrives as several
    // events split at every entity, so the whitespace around `&amp;` belongs
    // to the value. It is trimmed once, when the element closes.
    fn new(body: &'a str) -> Self {
        Self {
            reader: NsReader::from_str(body),
            limits: ApiLimits::default(),
            saw_rss_root: false,
            saw_channel: false,
            saw_rss_end: false,
            saw_channel_end: false,
        }
    }

    /// The next item, or `None` at the end of a complete feed.
    fn next_item(&mut self) -> Result<Option<FeedItem>, FeedParseFailure> {
        let mut item: Option<FeedItem> = None;
        let mut current_tag: Option<String> = None;
        let mut text = String::new();

        loop {
            let event = self.reader.read_event().map_err(FeedParseFailure::xml)?;
            match event {
                Event::Start(ref e) => {
                    let name = e.name();
                    let tag_name = name.as_ref();
                    if !self.saw_rss_root {
                        if tag_name != "rss" {
                            return Err(FeedParseFailure::new(
                                FeedFault::WrongRoot,
                                format!(
                                    "invalid Newznab XML feed root: expected rss, found {tag_name}"
                                ),
                            ));
                        }
                        self.saw_rss_root = true;
                    } else if tag_name == "channel" {
                        self.saw_channel = true;
                    } else if tag_name == "item" {
                        item = Some(FeedItem::default());
                        current_tag = None;
                    } else if let Some(item) = item.as_mut() {
                        text.clear();
                        current_tag = None;
                        match tag_name {
                            "title" | "guid" | "link" | "comments" | "pubDate" | "category" => {
                                current_tag = Some(tag_name.to_owned());
                            }
                            "enclosure" => push_enclosure(e, item),
                            name if is_attr_element(name) => {
                                push_attr_element(e, &mut item.pairs);
                                push_original_attr_element(
                                    e,
                                    self.reader.resolver(),
                                    &mut item.attributes,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                Event::Empty(ref e) => {
                    let name = e.name();
                    let tag_name = name.as_ref();
                    match item.as_mut() {
                        // Channel-level <limits>/<newznab:limits> (Newznab's own
                        // spelling) or <newznab:apilimits> (NNTmux's).
                        None => {
                            if is_api_limits_element(tag_name) {
                                for a in e.attributes().flatten() {
                                    apply_api_limit_attribute(
                                        &mut self.limits,
                                        a.key.as_ref(),
                                        &a.value,
                                    );
                                }
                            }
                        }
                        Some(item) if is_attr_element(tag_name) => {
                            push_attr_element(e, &mut item.pairs);
                            push_original_attr_element(
                                e,
                                self.reader.resolver(),
                                &mut item.attributes,
                            );
                        }
                        Some(item) if tag_name == "category" => item.push_category(String::new()),
                        Some(item) if tag_name == "enclosure" => push_enclosure(e, item),
                        Some(_) => {}
                    }
                }
                Event::Text(ref e) if current_tag.is_some() => text.push_str(&e.xml10_content()),
                Event::GeneralRef(ref e) if current_tag.is_some() => {
                    push_general_ref(&mut text, e);
                }
                Event::CData(ref e) if current_tag.is_some() => text.push_str(&e.xml10_content()),
                Event::End(ref e) => {
                    let name = e.name();
                    let tag_name = name.as_ref();
                    if current_tag.take().as_deref() == Some(tag_name) {
                        if let Some(item) = item.as_mut() {
                            close_element(tag_name, &mut text, item);
                        }
                    }
                    if tag_name == "rss" {
                        self.saw_rss_end = true;
                    } else if tag_name == "channel" {
                        self.saw_channel_end = true;
                    } else if tag_name == "item" {
                        if let Some(mut item) = item.take() {
                            use_size_attribute(&mut item);
                            return Ok(Some(item));
                        }
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }

        if !self.saw_rss_root || !self.saw_channel || !self.saw_rss_end || !self.saw_channel_end {
            return Err(FeedParseFailure::new(
                FeedFault::Incomplete,
                "invalid Newznab XML feed: missing rss/channel root",
            ));
        }
        Ok(None)
    }
}

fn is_attr_element(qualified_name: &str) -> bool {
    qualified_name == "attr" || qualified_name.ends_with(":attr")
}

fn push_enclosure(element: &BytesStart<'_>, item: &mut FeedItem) {
    parse_enclosure_attrs(
        element,
        &mut item.download_url,
        &mut item.size_bytes,
        &mut item.enclosure_type,
    );
}

/// Files the text of the element that closed. An empty one leaves what an
/// earlier element of the same name said.
fn close_element(tag_name: &str, text: &mut String, item: &mut FeedItem) {
    if tag_name == "category" {
        item.push_category(text.clone());
    }
    let value = text.trim().to_string();
    text.clear();
    if value.is_empty() {
        return;
    }
    match tag_name {
        "title" => item.title = Some(value),
        "guid" => item.guid = Some(value),
        "link" => item.link = Some(value),
        "comments" => item.comments = Some(value),
        "pubDate" => item.pub_date = Some(value),
        "category" => push_category_element(&value, &mut item.pairs),
        _ => {}
    }
}

/// Takes the size from the `size` attribute when the enclosure gave none.
fn use_size_attribute(item: &mut FeedItem) {
    if item.size_bytes.is_some_and(|size| size != 0) {
        return;
    }
    if let Some((_, value)) = item.pairs.iter().find(|(name, _)| name == "size") {
        item.size_bytes = value.replace(',', "").parse::<i64>().ok();
    }
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

/// A JSON answer without its items, which are proved and counted.
#[derive(Deserialize)]
pub(super) struct NewznabJsonResponse {
    pub(super) channel: Option<NewznabJsonChannel>,
    pub(super) error: Option<NewznabJsonErrorNode>,
    #[serde(default, alias = "apilimits")]
    limits: Option<NewznabJsonLimitsNode>,
}

#[derive(Deserialize)]
struct NewznabJsonLimitsNode {
    #[serde(rename = "@attributes", default)]
    attributes: Option<NewznabJsonLimitsAttrs>,
}

#[derive(Deserialize, Default)]
struct NewznabJsonLimitsAttrs {
    #[serde(default, alias = "apicurrent")]
    api_current: Option<String>,
    #[serde(default, alias = "apimax")]
    api_max: Option<String>,
    #[serde(default, alias = "grabcurrent")]
    grab_current: Option<String>,
    #[serde(default, alias = "grabmax")]
    grab_max: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct NewznabJsonChannel {
    item: Option<ProvedItems>,
    pub(super) account: Option<NewznabJsonAccountNode>,
}

#[derive(Deserialize)]
pub(super) struct NewznabJsonAccountNode {
    #[serde(rename = "@attributes")]
    pub(super) attributes: Option<NewznabJsonAccountAttrs>,
}

#[derive(Deserialize)]
pub(super) struct NewznabJsonAccountAttrs {
    pub(super) status: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct NewznabJsonErrorNode {
    #[serde(rename = "@attributes")]
    pub(super) attributes: Option<NewznabJsonErrorAttrs>,
}

#[derive(Deserialize)]
pub(super) struct NewznabJsonErrorAttrs {
    pub(super) code: Option<String>,
    pub(super) description: Option<String>,
}

/// The visitor methods for the JSON values that are neither list nor object.
macro_rules! visit_scalars {
    ($value:expr) => {
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok($value)
        }
    };
}

/// The items of an answer, a list or a lone one, each decoded and dropped.
struct ProvedItems {
    count: usize,
}

/// One item as far as proving goes. `Unfit` tells an item of the wrong shape
/// from one that is not JSON, which fails the decode.
#[derive(Deserialize)]
#[serde(untagged)]
enum ProvedItem {
    #[allow(dead_code)] // Decoded to be proved, never read.
    Fit(Box<NewznabJsonItem>),
    Unfit(serde::de::IgnoredAny),
}

impl<'de> Deserialize<'de> for ProvedItems {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemsVisitor;

        /// `None` when any item does not fit.
        type Count = Option<usize>;

        impl<'de> Visitor<'de> for ItemsVisitor {
            type Value = Count;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list of items or one item")
            }

            visit_scalars!(None);

            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Count, A::Error> {
                let mut count = Some(0);
                while let Some(item) = items.next_element::<ProvedItem>()? {
                    count = match item {
                        ProvedItem::Fit(_) => count.map(|count| count + 1),
                        ProvedItem::Unfit(_) => None,
                    };
                }
                Ok(count)
            }

            fn visit_map<A: MapAccess<'de>>(self, item: A) -> Result<Count, A::Error> {
                ProvedItem::deserialize(MapAccessDeserializer::new(item)).map(|item| match item {
                    ProvedItem::Fit(_) => Some(1),
                    ProvedItem::Unfit(_) => None,
                })
            }
        }

        deserializer
            .deserialize_any(ItemsVisitor)?
            .map(|count| Self { count })
            .ok_or_else(|| {
                D::Error::custom("data did not match any variant of untagged enum NewznabJsonItems")
            })
    }
}

/// A JSON answer read for its items alone.
#[derive(Deserialize)]
struct JsonItemsAnswer<'a> {
    #[serde(borrow)]
    channel: Option<JsonItemsChannel<'a>>,
}

#[derive(Deserialize)]
struct JsonItemsChannel<'a> {
    #[serde(borrow)]
    item: Option<ElementsOr<'a, NewznabJsonItem, NewznabJsonItem>>,
}

#[derive(Deserialize)]
struct NewznabJsonItem {
    title: Option<String>,
    guid: Option<String>,
    link: Option<String>,
    comments: Option<String>,
    #[serde(rename = "pubDate")]
    pub_date: Option<String>,
    enclosure: Option<NewznabJsonEnclosure>,
    attr: Option<NewznabJsonAttributes>,
    #[serde(rename = "newznab:attr")]
    newznab_attr: Option<NewznabJsonAttributes>,
    #[serde(rename = "torznab:attr")]
    torznab_attr: Option<NewznabJsonAttributes>,
    #[serde(default)]
    category: Option<NewznabJsonCategories>,
}

impl From<NewznabJsonItem> for FeedItem {
    fn from(item: NewznabJsonItem) -> Self {
        let enclosure = item.enclosure.and_then(|enclosure| enclosure.attributes);
        let (download_url, length, enclosure_type) =
            enclosure.map_or((None, None, None), |e| (e.url, e.length, e.mime_type));
        let mut feed_item = Self {
            title: item.title,
            guid: item.guid,
            link: item.link,
            comments: item.comments,
            pub_date: item.pub_date,
            download_url,
            size_bytes: length.and_then(|v| v.replace(',', "").parse::<i64>().ok()),
            enclosure_type,
            ..Self::default()
        };

        for (namespace, group) in [
            (None, item.attr),
            (Some("newznab"), item.newznab_attr),
            (Some("torznab"), item.torznab_attr),
        ] {
            for node in group.into_iter().flat_map(NewznabJsonAttributes::into_vec) {
                let Some(attrs) = node.attributes else {
                    continue;
                };
                if let (Some(name), Some(value)) = (attrs.name, attrs.value) {
                    feed_item.pairs.push((name.clone(), value.clone()));
                    feed_item.attributes.push(PluginReleaseAttribute {
                        origin: PluginReleaseAttributeOrigin::Attribute,
                        namespace: namespace.map(str::to_owned),
                        namespace_uri: None,
                        name,
                        value,
                    });
                }
            }
        }
        for category in item
            .category
            .map(NewznabJsonCategories::into_vec)
            .unwrap_or_default()
        {
            push_category_element(&category, &mut feed_item.pairs);
            feed_item.push_category(category);
        }
        feed_item
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NewznabJsonCategories {
    One(String),
    Many(Vec<String>),
}

impl NewznabJsonCategories {
    fn into_vec(self) -> Vec<String> {
        match self {
            NewznabJsonCategories::One(value) => vec![value],
            NewznabJsonCategories::Many(values) => values,
        }
    }
}

#[derive(Deserialize)]
struct NewznabJsonEnclosure {
    #[serde(rename = "@attributes")]
    attributes: Option<NewznabJsonEnclosureAttrs>,
}

#[derive(Deserialize)]
struct NewznabJsonEnclosureAttrs {
    url: Option<String>,
    length: Option<String>,
    #[serde(rename = "type")]
    mime_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NewznabJsonAttributes {
    Many(Vec<NewznabJsonAttributeNode>),
    One(Box<NewznabJsonAttributeNode>),
}

impl NewznabJsonAttributes {
    fn into_vec(self) -> Vec<NewznabJsonAttributeNode> {
        match self {
            NewznabJsonAttributes::Many(v) => v,
            NewznabJsonAttributes::One(v) => vec![*v],
        }
    }
}

#[derive(Deserialize)]
struct NewznabJsonAttributeNode {
    #[serde(rename = "@attributes")]
    attributes: Option<NewznabJsonAttributeAttrs>,
}

#[derive(Deserialize)]
struct NewznabJsonAttributeAttrs {
    name: Option<String>,
    value: Option<String>,
}

/// Whether a JSON answer has a channel that lists no item. Each member is
/// decoded and dropped.
pub(super) fn json_channel_is_empty(text: &str) -> bool {
    serde_json::from_str::<HashMap<String, Outline>>(text)
        .ok()
        .and_then(|answer| answer.get("channel").map(|channel| !channel.has_items))
        .unwrap_or(false)
}

/// What is asked of a value: whether it is null or an empty list, and whether
/// its `item` member, when it is an object that has one, is neither.
struct Outline {
    blank: bool,
    has_items: bool,
}

impl<'de> Deserialize<'de> for Outline {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OutlineVisitor;

        impl<'de> Visitor<'de> for OutlineVisitor {
            type Value = Outline;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            visit_scalars!(Outline {
                blank: false,
                has_items: false,
            });

            fn visit_unit<E: serde::de::Error>(self) -> Result<Outline, E> {
                Ok(Outline {
                    blank: true,
                    has_items: false,
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Outline, A::Error> {
                let mut blank = true;
                while values.next_element::<serde_json::Value>()?.is_some() {
                    blank = false;
                }
                Ok(Outline {
                    blank,
                    has_items: false,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Outline, A::Error> {
                let mut has_items = false;
                while let Some(name) = members.next_key::<String>()? {
                    let member: Outline = members.next_value()?;
                    if name == "item" {
                        has_items = !member.blank;
                    }
                }
                Ok(Outline {
                    blank: false,
                    has_items,
                })
            }
        }

        deserializer.deserialize_any(OutlineVisitor)
    }
}
