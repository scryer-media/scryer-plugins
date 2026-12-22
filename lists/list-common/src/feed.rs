//! RSS 2.0, RSS 1.0 and Atom parsing for list feeds.
//!
//! Only what a list needs is kept: each entry's title, links, guids,
//! categories and any id-bearing elements. Ids are read from `imdb://`,
//! `tmdb://` and `tvdb://` guids (the Plex watchlist convention), from IMDb,
//! TMDb and TVDB page URLs, from elements named like `imdb_id`, `tmdbid` or
//! `tvdb`, and from newznab-style `<attr name="imdb" value="..."/>`.

use std::io::{self, BufRead, Read};

use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::{BytesRef, BytesStart, Event};
use scryer_plugin_sdk::{ListMediaKind, PluginError};

use crate::error::invalid_response;
use crate::http::stream_error;
use crate::ids::{Ids, normalize_imdb, positive_id, split_title_year, year_from_date};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedEntry {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub ids: Ids,
    pub kind: Option<ListMediaKind>,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Feed {
    pub title: Option<String>,
    pub link: Option<String>,
    pub entries: Vec<FeedEntry>,
}

#[derive(Default)]
struct RawEntry {
    title: String,
    year: String,
    links: Vec<String>,
    guids: Vec<String>,
    categories: Vec<String>,
    imdb: Vec<String>,
    tmdb: Vec<String>,
    tvdb: Vec<String>,
}

fn local(event: &BytesStart<'_>) -> String {
    event.local_name().as_ref().to_ascii_lowercase()
}

fn attribute(event: &BytesStart<'_>, name: &str) -> Option<String> {
    event
        .attributes()
        .flatten()
        .find(|attribute| {
            attribute
                .key
                .local_name()
                .as_ref()
                .eq_ignore_ascii_case(name)
        })
        .and_then(|attribute| attribute.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_reference(reference: &BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = reference.resolve_char_ref() {
        return ch.to_string();
    }
    match reference.xml_content(XmlVersion::Implicit1_0).as_ref() {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        "nbsp" => " ".to_string(),
        other => format!("&{other};"),
    }
}

fn is_entry(name: &str) -> bool {
    name == "item" || name == "entry"
}

fn id_field(name: &str) -> Option<&'static str> {
    match name {
        "imdb" | "imdbid" | "imdb_id" | "imdb-id" => Some("imdb"),
        "tmdb" | "tmdbid" | "tmdb_id" | "tmdb-id" => Some("tmdb"),
        "tvdb" | "tvdbid" | "tvdb_id" | "tvdb-id" => Some("tvdb"),
        _ => None,
    }
}

fn push_id(entry: &mut RawEntry, which: &str, value: String) {
    match which {
        "imdb" => entry.imdb.push(value),
        "tmdb" => entry.tmdb.push(value),
        _ => entry.tvdb.push(value),
    }
}

/// Apply attribute-carried data from a start or empty element.
fn apply_attributes(entry: &mut RawEntry, name: &str, event: &BytesStart<'_>) {
    match name {
        "link" => {
            if let Some(href) = attribute(event, "href") {
                entry.links.push(href);
            }
        }
        "category" => {
            if let Some(term) = attribute(event, "term") {
                entry.categories.push(term);
            }
        }
        "attr" => {
            if let (Some(key), Some(value)) = (attribute(event, "name"), attribute(event, "value"))
                && let Some(which) = id_field(&key.to_ascii_lowercase())
            {
                push_id(entry, which, value);
            }
        }
        _ => {}
    }
}

fn apply_text(entry: &mut RawEntry, name: &str, text: String) {
    if text.is_empty() {
        return;
    }
    match name {
        "title" => entry.title = text,
        "year" => entry.year = text,
        "link" => entry.links.push(text),
        "guid" | "id" => entry.guids.push(text),
        "category" => entry.categories.push(text),
        other => {
            if let Some(which) = id_field(other) {
                push_id(entry, which, text);
            }
        }
    }
}

/// A stream of text with every invalid UTF-8 sequence replaced, as
/// [`String::from_utf8_lossy`] replaces it. It holds one piece of the source at
/// a time.
struct LossyText<R> {
    source: R,
    /// Text ready to be read, from `used` on.
    ready: String,
    used: usize,
    /// The start of a character whose end is in the next piece: at most three
    /// bytes.
    partial: Vec<u8>,
    ended: bool,
}

impl<R: BufRead> LossyText<R> {
    fn new(source: R) -> Self {
        Self {
            source,
            ready: String::new(),
            used: 0,
            partial: Vec::new(),
            ended: false,
        }
    }

    fn refill(&mut self) -> io::Result<()> {
        self.ready.clear();
        self.used = 0;
        while self.ready.is_empty() && !self.ended {
            let piece = self.source.fill_buf()?;
            let read = piece.len();
            self.ended = read == 0;
            self.partial.extend_from_slice(piece);
            self.source.consume(read);
            let complete = if self.ended {
                self.partial.len()
            } else {
                complete_text(&self.partial)
            };
            let rest = self.partial.split_off(complete);
            let bytes = std::mem::replace(&mut self.partial, rest);
            self.ready = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            };
        }
        Ok(())
    }
}

/// How much of `bytes` ends with whole characters. A start of a character that
/// more bytes could complete is left out.
fn complete_text(bytes: &[u8]) -> usize {
    let tail = bytes.len().saturating_sub(3);
    (tail..bytes.len())
        .find(|start| {
            std::str::from_utf8(&bytes[*start..])
                .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
        })
        .unwrap_or(bytes.len())
}

impl<R: BufRead> BufRead for LossyText<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.used == self.ready.len() {
            self.refill()?;
        }
        Ok(&self.ready.as_bytes()[self.used..])
    }

    fn consume(&mut self, amount: usize) {
        self.used = self.used.saturating_add(amount).min(self.ready.len());
    }
}

impl<R: BufRead> Read for LossyText<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut available = self.fill_buf()?;
        let count = available.read(out)?;
        self.consume(count);
        Ok(count)
    }
}

/// Parse a feed as it is read, so that only the element at hand and the
/// entries found are in memory. A document with no RSS or Atom root, or one
/// that is not well-formed XML, is an unreadable answer (`invalid_response`).
pub fn parse_feed(body: impl BufRead) -> Result<Feed, PluginError> {
    let mut reader = Reader::from_reader(LossyText::new(body));
    reader.config_mut().trim_text(false);

    let mut feed = Feed::default();
    let mut saw_root = false;
    let mut stack: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut entry: Option<(usize, RawEntry)> = None;

    let mut buffer = Vec::new();

    loop {
        buffer.clear();
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| match error {
                quick_xml::Error::Io(error) => stream_error(&error),
                error => invalid_response(format_args!("the feed is not well-formed XML: {error}")),
            })?;
        match event {
            Event::Start(start) => {
                let name = local(&start);
                if stack.is_empty() && matches!(name.as_str(), "rss" | "rdf" | "feed") {
                    saw_root = true;
                }
                if entry.is_none() && is_entry(&name) {
                    entry = Some((stack.len(), RawEntry::default()));
                } else if let Some((_, raw)) = entry.as_mut() {
                    apply_attributes(raw, &name, &start);
                } else if name == "link"
                    && feed.link.is_none()
                    && let Some(href) = attribute(&start, "href")
                {
                    feed.link = Some(href);
                }
                stack.push(name);
                text.clear();
            }
            Event::Empty(empty) => {
                let name = local(&empty);
                if let Some((_, raw)) = entry.as_mut() {
                    apply_attributes(raw, &name, &empty);
                } else if name == "link"
                    && feed.link.is_none()
                    && let Some(href) = attribute(&empty, "href")
                {
                    feed.link = Some(href);
                }
            }
            Event::Text(chunk) => text.push_str(&chunk.xml_content(XmlVersion::Implicit1_0)),
            Event::CData(chunk) => text.push_str(&chunk.xml_content(XmlVersion::Implicit1_0)),
            Event::GeneralRef(reference) => text.push_str(&resolve_reference(&reference)),
            Event::End(_) => {
                let Some(name) = stack.pop() else {
                    return Err(invalid_response("the feed is not well-formed XML"));
                };
                let value = text.trim().to_string();
                text.clear();
                match entry.as_mut() {
                    Some((depth, _)) if *depth == stack.len() && is_entry(&name) => {
                        if let Some((_, raw)) = entry.take()
                            && let Some(parsed) = finish_entry(raw)
                        {
                            feed.entries.push(parsed);
                        }
                    }
                    Some((_, raw)) => apply_text(raw, &name, value),
                    None => {
                        let parent = stack.last().map(String::as_str);
                        if matches!(parent, Some("channel" | "feed")) {
                            if name == "title" && feed.title.is_none() && !value.is_empty() {
                                feed.title = Some(value);
                            } else if name == "link" && feed.link.is_none() && !value.is_empty() {
                                feed.link = Some(value);
                            }
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !saw_root {
        return Err(invalid_response("the document is not an RSS or Atom feed"));
    }
    Ok(feed)
}

fn kind_from_category(category: &str) -> Option<ListMediaKind> {
    match category.trim().to_ascii_lowercase().as_str() {
        "movie" | "movies" | "film" | "films" => Some(ListMediaKind::Movie),
        "show" | "shows" | "tv" | "tvshow" | "tv show" | "series" => Some(ListMediaKind::Series),
        _ => None,
    }
}

/// Ids and a kind read from one guid or link value.
fn scan_reference(value: &str, ids: &mut Ids, kind: &mut Option<ListMediaKind>) {
    let lower = value.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("tmdb://") {
        *ids = std::mem::take(ids).with_tmdb(Some(rest.to_string()));
    } else if let Some(rest) = lower.strip_prefix("tvdb://") {
        *ids = std::mem::take(ids).with_tvdb(Some(rest.to_string()));
    } else if lower.contains("themoviedb.org/") {
        for (segment, segment_kind) in [
            ("/movie/", ListMediaKind::Movie),
            ("/tv/", ListMediaKind::Series),
        ] {
            if let Some((_, rest)) = lower.split_once(segment) {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if positive_id(&digits).is_some() {
                    *ids = std::mem::take(ids).with_tmdb(Some(digits));
                    kind.get_or_insert(segment_kind);
                }
            }
        }
    } else if lower.contains("thetvdb.com/")
        && lower.contains("id=")
        && let Some((_, rest)) = lower.split_once("id=")
    {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        *ids = std::mem::take(ids).with_tvdb(Some(digits));
    }
    if lower.starts_with("imdb://") || lower.contains("imdb.com/") || lower.starts_with("tt") {
        *ids = std::mem::take(ids).with_imdb(normalize_imdb(value));
    }
}

fn finish_entry(raw: RawEntry) -> Option<FeedEntry> {
    let mut ids = Ids::default();
    let mut kind = raw
        .categories
        .iter()
        .find_map(|category| kind_from_category(category));
    for value in raw.guids.iter().chain(raw.links.iter()) {
        scan_reference(value, &mut ids, &mut kind);
    }
    for value in raw.imdb {
        ids = ids.with_imdb(Some(value));
    }
    for value in raw.tmdb {
        ids = ids.with_tmdb(Some(value));
    }
    for value in raw.tvdb {
        ids = ids.with_tvdb(Some(value));
    }
    let (title, title_year) = split_title_year(&raw.title);
    let year = year_from_date(&raw.year).or(title_year);
    let title = (!title.is_empty()).then_some(title);
    if title.is_none() && ids.is_empty() {
        return None;
    }
    Some(FeedEntry {
        title,
        year,
        ids,
        kind,
        link: raw.links.into_iter().next(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/" xmlns:x="urn:fixture">
  <channel>
    <title>Fixture Watchlist &amp; Friends</title>
    <link>https://feeds.example.test/watchlist</link>
    <item>
      <title>Fixture Feature One (2030)</title>
      <category>movie</category>
      <guid isPermaLink="false">imdb://tt9900001</guid>
      <guid isPermaLink="false">tmdb://990001</guid>
      <media:content url="https://images.example.test/1.jpg"/>
    </item>
    <item>
      <title><![CDATA[Fixture Serial Two]]></title>
      <category>show</category>
      <guid>tvdb://880002</guid>
    </item>
    <item>
      <title>Fixture &#8220;Three&#8221; 2029</title>
      <link>https://www.themoviedb.org/movie/990003-fixture-three</link>
    </item>
    <item>
      <title>Fixture Four</title>
      <x:tmdbid>990004</x:tmdbid>
      <attr name="imdb" value="tt9900004"/>
    </item>
    <item><description>no title, no ids</description></item>
  </channel>
</rss>"#;

    #[test]
    fn rss_entries_carry_ids_kinds_and_years() {
        let feed = parse_feed(RSS.as_bytes()).unwrap();
        assert_eq!(feed.title.as_deref(), Some("Fixture Watchlist & Friends"));
        assert_eq!(
            feed.link.as_deref(),
            Some("https://feeds.example.test/watchlist")
        );
        assert_eq!(feed.entries.len(), 4);

        let one = &feed.entries[0];
        assert_eq!(one.title.as_deref(), Some("Fixture Feature One"));
        assert_eq!(one.year, Some(2030));
        assert_eq!(one.kind, Some(ListMediaKind::Movie));
        assert_eq!(one.ids.imdb.as_deref(), Some("tt9900001"));
        assert_eq!(one.ids.tmdb.as_deref(), Some("990001"));

        let two = &feed.entries[1];
        assert_eq!(two.title.as_deref(), Some("Fixture Serial Two"));
        assert_eq!(two.kind, Some(ListMediaKind::Series));
        assert_eq!(two.ids.tvdb.as_deref(), Some("880002"));

        let three = &feed.entries[2];
        assert_eq!(
            three.title.as_deref(),
            Some("Fixture \u{201c}Three\u{201d}")
        );
        assert_eq!(three.year, Some(2029));
        assert_eq!(three.ids.tmdb.as_deref(), Some("990003"));
        assert_eq!(three.kind, Some(ListMediaKind::Movie));

        let four = &feed.entries[3];
        assert_eq!(four.ids.tmdb.as_deref(), Some("990004"));
        assert_eq!(four.ids.imdb.as_deref(), Some("tt9900004"));
    }

    #[test]
    fn atom_entries_read_href_links_and_terms() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Fixture Atom</title>
  <link href="https://feeds.example.test/atom"/>
  <entry>
    <title>Fixture Atom Film</title>
    <id>urn:fixture:1</id>
    <link href="https://www.imdb.com/title/tt9900010/"/>
    <category term="movie"/>
  </entry>
</feed>"#;
        let feed = parse_feed(atom.as_bytes()).unwrap();
        assert_eq!(feed.title.as_deref(), Some("Fixture Atom"));
        assert_eq!(
            feed.link.as_deref(),
            Some("https://feeds.example.test/atom")
        );
        assert_eq!(feed.entries[0].ids.imdb.as_deref(), Some("tt9900010"));
        assert_eq!(feed.entries[0].kind, Some(ListMediaKind::Movie));
    }

    #[test]
    fn non_feeds_are_invalid_responses() {
        for body in [
            "<html><body>nope</body></html>",
            "{\"not\":\"xml\"}",
            "<rss><channel><item><title>x</item></channel></rss>",
        ] {
            let error = parse_feed(body.as_bytes()).unwrap_err();
            assert_eq!(
                error.code,
                scryer_plugin_sdk::PluginErrorCode::from(
                    scryer_plugin_pdk::error::codes::INVALID_RESPONSE
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn a_feed_reads_the_same_whatever_the_pieces() {
        let mut feed = b"\xEF\xBB\xBF<rss><channel><title>Caf\xC3\xA9 \xF0\x9F\x8E\xAC".to_vec();
        feed.extend_from_slice(b" \xFF\xE2\x82</title><item><title>Synthetic Feature (2019)");
        feed.extend_from_slice(b"</title><guid>imdb://tt9900011</guid></item></channel></rss>");
        let expected = parse_feed(String::from_utf8_lossy(&feed).as_bytes()).unwrap();
        assert_eq!(
            expected.title.as_deref(),
            Some("Caf\u{e9} \u{1f3ac} \u{fffd}\u{fffd}")
        );
        assert_eq!(expected.entries.len(), 1);
        for size in 3..=9 {
            let pieces = io::BufReader::with_capacity(size, feed.as_slice());
            assert_eq!(parse_feed(pieces).unwrap(), expected, "pieces of {size}");
        }
    }

    #[test]
    fn lossy_text_is_what_the_whole_document_decodes_to() {
        let bytes = b"a\xE2\x82\xACb\xE2\x82c\xF0\x9F\x8E\xFF\xC3\xA9\xF0\x9F";
        for size in 1..=bytes.len() {
            let mut text = String::new();
            LossyText::new(io::BufReader::with_capacity(size, bytes.as_slice()))
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, String::from_utf8_lossy(bytes), "pieces of {size}");
        }
    }

    #[test]
    fn a_feed_the_host_does_not_hand_over_is_not_called_malformed() {
        struct Lost;
        impl Read for Lost {
            fn read(&mut self, _out: &mut [u8]) -> io::Result<usize> {
                Err(scryer_plugin_pdk::held::HeldError::Incomplete.into())
            }
        }
        let error = parse_feed(io::BufReader::new(Lost)).unwrap_err();
        assert_eq!(error.code, scryer_plugin_sdk::PluginErrorCode::Permanent);
    }
}
