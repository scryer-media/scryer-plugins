//! Peak live heap and wall time of one search over a large synthetic HTML,
//! JSON and XML answer, plus the exact results each answer must produce.
//!
//! The counting allocator below wraps the system allocator for the whole test
//! binary; nextest runs every test in its own process, so the counters of one
//! test never see another's allocations. The measurement tests are ignored by
//! default and printed with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use scryer_plugin_sdk::{PluginSearchRequest, PluginSearchResult};

use scryer_plugin_sdk::host::PluginHttpRequest;

use super::{EngineError, EngineHost, PluginHttpResponse, parse_definition, search_with_host};

struct CountingAllocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call forwards to `System` with the caller's layout unchanged;
// the counters only observe sizes and never touch the returned memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let address = pointer.addr();
        // SAFETY: forwarded unchanged.
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            // A block that moves lives twice until its content is copied.
            if moved.addr() != address {
                PEAK.fetch_max(LIVE.load(Ordering::Relaxed) + new_size, Ordering::Relaxed);
            }
            if new_size >= layout.size() {
                let grown = new_size - layout.size();
                let live = LIVE.fetch_add(grown, Ordering::Relaxed) + grown;
                PEAK.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// A host that answers each request with the next prepared response.
struct FixedHost {
    responses: std::collections::VecDeque<PluginHttpResponse>,
    requests: Vec<String>,
}

impl EngineHost for FixedHost {
    async fn http(
        &mut self,
        request: PluginHttpRequest,
    ) -> Result<PluginHttpResponse, EngineError> {
        self.requests.push(request.url);
        self.responses
            .pop_front()
            .ok_or_else(|| EngineError::Message("unexpected HTTP request".to_string()))
    }

    async fn state_get(&mut self, _key: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }

    async fn state_set(&mut self, _key: &str, _value: Vec<u8>) -> Result<(), String> {
        Ok(())
    }

    async fn wall_now_millis(&mut self) -> Result<u64, String> {
        Ok(0)
    }

    async fn pace_request(&mut self, _state_key: &str, _delay: Duration) -> Result<(), String> {
        Ok(())
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

const HTML_DEFINITION: &str = r#"
id: synthetic-html
name: Synthetic HTML Tracker
type: private
links: [https://tracker.example.invalid/]
caps:
  categorymappings:
    - { id: 1, cat: Movies, desc: Movies }
    - { id: 2, cat: TV, desc: TV }
search:
  paths:
    - path: browse.php
      inputs: { q: "{{ .Keywords }}" }
  error:
    - selector: div.error
  rows:
    selector: "table#torrents > tbody > tr:has(a.title)"
  fields:
    category:
      selector: td.cat a
      attribute: href
      filters:
        - { name: regexp, args: "cat=(\\d+)" }
    title:
      selector: a.title
    details:
      selector: a.title
      attribute: href
    download:
      selector: a.dl
      attribute: href
    size:
      selector: td.size
    seeders:
      selector: td.seeders
    leechers:
      selector: td.leechers
    date:
      selector: td.date
      filters:
        - { name: re_replace, args: ["\\s+", " "] }
        - { name: dateparse, args: "yyyy-MM-dd HH:mm" }
    downloadvolumefactor:
      case:
        "span:contains(\"Freeleech\")": 0
        "*": 1
    uploadvolumefactor:
      text: 1
"#;

const JSON_DEFINITION: &str = r#"
id: synthetic-json
name: Synthetic JSON Tracker
type: private
links: [https://api.example.invalid/]
caps:
  categorymappings:
    - { id: 1, cat: Movies, desc: Movies }
    - { id: 2, cat: TV, desc: TV }
search:
  paths:
    - path: api/torrents
      inputs: { q: "{{ .Keywords }}" }
      response: { type: json }
  rows:
    selector: data
  fields:
    category: { selector: category }
    title: { selector: name }
    details: { selector: info }
    download: { selector: link }
    infohash: { selector: hash }
    size: { selector: size }
    seeders: { selector: seeders }
    leechers: { selector: leechers }
    date: { selector: added }
"#;

const XML_DEFINITION: &str = r#"
id: synthetic-xml
name: Synthetic XML Tracker
type: private
links: [https://feed.example.invalid/]
caps:
  categorymappings:
    - { id: 1, cat: Movies, desc: Movies }
    - { id: 2, cat: TV, desc: TV }
search:
  paths:
    - path: rss
      inputs: { q: "{{ .Keywords }}" }
      response: { type: xml }
  rows:
    selector: item
  fields:
    category: { selector: category }
    title: { selector: title }
    details: { selector: guid }
    download: { selector: enclosure, attribute: url }
    size: { selector: size }
    seeders: { selector: seeders }
    leechers: { selector: peers }
    date: { selector: pubDate }
"#;

fn html_page(rows: usize) -> String {
    let mut page = String::from(
        "<!DOCTYPE html><html><head><title>Browse</title><style>td{color:red}</style></head>\
         <body><div id=nav><a href=/>Home</a></div><table id=torrents><thead><tr><th>Cat</th>\
         <th>Name</th><th>DL</th><th>Size</th><th>S</th><th>L</th><th>Added</th></tr></thead><tbody>",
    );
    for index in 0..rows {
        let category = index % 2 + 1;
        let label = if category == 1 { "Movies" } else { "TV" };
        let freeleech = if index % 3 == 0 {
            " <span class=tag>Freeleech</span>"
        } else {
            ""
        };
        page.push_str(&format!(
            "<tr><td class=cat><a href=\"browse.php?cat={category}\">{label}</a></td>\
             <td><a class=title href=\"details.php?id={index}\">Synthetic Release {index} 1080p</a>{freeleech}</td>\
             <td><a class=dl href=\"download.php?id={index}\">DL</a></td>\
             <td class=size>1.5 GB</td><td class=seeders>{}</td><td class=leechers>{}</td>\
             <td class=date>2026-01-02   10:30</td></tr>",
            index % 100,
            index % 7
        ));
    }
    page.push_str("</tbody></table><div id=footer>Synthetic footer</div></body></html>");
    page
}

fn json_page(rows: usize) -> String {
    let mut page = String::from("{\"total\":");
    page.push_str(&rows.to_string());
    page.push_str(",\"data\":[");
    for index in 0..rows {
        if index > 0 {
            page.push(',');
        }
        page.push_str(&format!(
            "{{\"id\":{index},\"name\":\"Synthetic Release {index} 1080p\",\"category\":{},\
             \"info\":\"https://api.example.invalid/t/{index}\",\
             \"link\":\"https://api.example.invalid/dl/{index}.torrent\",\
             \"hash\":\"{index:040x}\",\"size\":1610612736,\"seeders\":{},\"leechers\":{},\
             \"added\":\"2026-01-02T10:30:00Z\",\"tags\":[\"x264\",\"web\"],\
             \"uploader\":{{\"name\":\"synthetic\",\"rank\":3}}}}",
            index % 2 + 1,
            index % 100,
            index % 7
        ));
    }
    page.push_str("]}");
    page
}

fn xml_page(rows: usize) -> String {
    let mut page = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel>\
         <title>Synthetic Feed</title>",
    );
    for index in 0..rows {
        page.push_str(&format!(
            "<item><title>Synthetic Release {index} 1080p</title>\
             <guid>https://feed.example.invalid/t/{index}</guid>\
             <enclosure url=\"https://feed.example.invalid/dl/{index}.torrent\" length=\"1610612736\" type=\"application/x-bittorrent\"/>\
             <category>{}</category><size>1610612736</size><seeders>{}</seeders><peers>{}</peers>\
             <pubDate>Fri, 02 Jan 2026 10:30:00 +0000</pubDate></item>",
            index % 2 + 1,
            index % 100,
            index % 7
        ));
    }
    page.push_str("</channel></rss>");
    page
}

struct Measured {
    results: Vec<PluginSearchResult>,
    requests: Vec<String>,
    peak_bytes: usize,
    elapsed: Duration,
}

fn run(definition: &str, body: String) -> Measured {
    run_pages(definition, vec![body])
}

fn run_pages(definition: &str, bodies: Vec<String>) -> Measured {
    let definition = parse_definition(definition).unwrap();
    let request = PluginSearchRequest {
        query: "synthetic".to_string(),
        ..PluginSearchRequest::default()
    };
    let mut host = FixedHost {
        responses: bodies
            .into_iter()
            .map(|body| PluginHttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                set_cookie_headers: Vec::new(),
                body: body.into_bytes(),
            })
            .collect(),
        requests: Vec::new(),
    };
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let started = Instant::now();
    let response = block_on(search_with_host(
        &mut host,
        definition,
        request,
        BTreeMap::new(),
    ));
    let elapsed = started.elapsed();
    let peak_bytes = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    let response = match response {
        Ok(response) => response,
        Err(error) => panic!("search failed: {error}"),
    };
    Measured {
        results: response.results,
        requests: host.requests,
        peak_bytes,
        elapsed,
    }
}

fn report(label: &str, body_bytes: usize, measured: &Measured) {
    eprintln!(
        "measure {label}: body={body_bytes} B rows={} peak_heap={} B ({:.2}x body) time={:.1} ms",
        measured.results.len(),
        measured.peak_bytes,
        measured.peak_bytes as f64 / body_bytes as f64,
        measured.elapsed.as_secs_f64() * 1000.0
    );
}

const MEASURED_ROWS: usize = 5_000;
const CHECKED_ROWS: usize = 30;

fn assert_html_results(results: &[PluginSearchResult], rows: usize) {
    assert_eq!(results.len(), rows);
    for (index, result) in [(0, &results[0]), (rows - 1, &results[rows - 1])] {
        assert_eq!(result.title, format!("Synthetic Release {index} 1080p"));
        assert_eq!(
            result.info_url.as_deref(),
            Some(format!("https://tracker.example.invalid/details.php?id={index}").as_str())
        );
        assert_eq!(
            result.download_url.as_deref(),
            Some(format!("https://tracker.example.invalid/download.php?id={index}").as_str())
        );
        assert_eq!(
            result.guid.as_deref(),
            Some(format!("download.php?id={index}").as_str())
        );
        assert_eq!(result.size_bytes, Some(1_610_612_736));
        assert_eq!(result.seeders, Some((index % 100) as i64));
        assert_eq!(result.leechers, Some((index % 7) as i64));
        assert_eq!(result.peers, Some((index % 100 + index % 7) as i64));
        assert_eq!(
            result.published_at.as_deref(),
            Some("2026-01-02T10:30:00+00:00")
        );
        let category = index % 2 + 1;
        assert_eq!(result.provider_categories, vec![category.to_string()]);
        assert_eq!(
            result.categories,
            vec![if category == 1 { "Movies" } else { "TV" }.to_string()]
        );
        let freeleech = index % 3 == 0;
        assert_eq!(
            result.download_volume_factor,
            Some(if freeleech { 0.0 } else { 1.0 })
        );
        assert_eq!(result.upload_volume_factor, Some(1.0));
    }
    // The `:contains` case is read per row, not leaked from a neighbour.
    for (index, result) in results.iter().enumerate() {
        assert_eq!(
            result.download_volume_factor,
            Some(if index % 3 == 0 { 0.0 } else { 1.0 }),
            "row {index}"
        );
    }
}

fn assert_json_results(results: &[PluginSearchResult], rows: usize) {
    assert_eq!(results.len(), rows);
    for (index, result) in [(0, &results[0]), (rows - 1, &results[rows - 1])] {
        assert_eq!(result.title, format!("Synthetic Release {index} 1080p"));
        assert_eq!(
            result.info_url.as_deref(),
            Some(format!("https://api.example.invalid/t/{index}").as_str())
        );
        assert_eq!(
            result.download_url.as_deref(),
            Some(format!("https://api.example.invalid/dl/{index}.torrent").as_str())
        );
        assert_eq!(result.info_hash_v1, Some(format!("{index:040x}")));
        assert_eq!(result.size_bytes, Some(1_610_612_736));
        assert_eq!(result.seeders, Some((index % 100) as i64));
        assert_eq!(result.leechers, Some((index % 7) as i64));
        assert_eq!(
            result.published_at.as_deref(),
            Some("2026-01-02T10:30:00+00:00")
        );
        let category = index % 2 + 1;
        assert_eq!(result.provider_categories, vec![category.to_string()]);
        assert_eq!(
            result.categories,
            vec![if category == 1 { "Movies" } else { "TV" }.to_string()]
        );
    }
}

fn assert_xml_results(results: &[PluginSearchResult], rows: usize) {
    assert_eq!(results.len(), rows);
    for (index, result) in [(0, &results[0]), (rows - 1, &results[rows - 1])] {
        assert_eq!(result.title, format!("Synthetic Release {index} 1080p"));
        assert_eq!(
            result.info_url.as_deref(),
            Some(format!("https://feed.example.invalid/t/{index}").as_str())
        );
        assert_eq!(
            result.download_url.as_deref(),
            Some(format!("https://feed.example.invalid/dl/{index}.torrent").as_str())
        );
        assert_eq!(result.size_bytes, Some(1_610_612_736));
        assert_eq!(result.seeders, Some((index % 100) as i64));
        assert_eq!(result.leechers, Some((index % 7) as i64));
        assert_eq!(
            result.published_at.as_deref(),
            Some("2026-01-02T10:30:00+00:00")
        );
        let category = index % 2 + 1;
        assert_eq!(
            result.categories,
            vec![if category == 1 { "Movies" } else { "TV" }.to_string()]
        );
    }
}

#[test]
fn a_synthetic_html_page_yields_every_row_exactly() {
    let measured = run(HTML_DEFINITION, html_page(CHECKED_ROWS));
    assert_eq!(
        measured.requests,
        vec!["https://tracker.example.invalid/browse.php?q=synthetic".to_string()]
    );
    assert_html_results(&measured.results, CHECKED_ROWS);
}

#[test]
fn a_synthetic_json_answer_yields_every_row_exactly() {
    let measured = run(JSON_DEFINITION, json_page(CHECKED_ROWS));
    assert_eq!(
        measured.requests,
        vec!["https://api.example.invalid/api/torrents?q=synthetic".to_string()]
    );
    assert_json_results(&measured.results, CHECKED_ROWS);
}

#[test]
fn a_synthetic_xml_feed_yields_every_row_exactly() {
    let measured = run(XML_DEFINITION, xml_page(CHECKED_ROWS));
    assert_eq!(
        measured.requests,
        vec!["https://feed.example.invalid/rss?q=synthetic".to_string()]
    );
    assert_xml_results(&measured.results, CHECKED_ROWS);
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_html_search() {
    let page = html_page(MEASURED_ROWS);
    let bytes = page.len();
    let measured = run(HTML_DEFINITION, page);
    report("html", bytes, &measured);
    assert_html_results(&measured.results, MEASURED_ROWS);
}

/// The HTML tracker with a second search path, so the first page's results
/// are carried across a request.
fn two_path_html_definition() -> String {
    HTML_DEFINITION.replace(
        "    - path: browse.php\n      inputs: { q: \"{{ .Keywords }}\" }\n",
        "    - path: browse.php\n      inputs: { q: \"{{ .Keywords }}\" }\n    - path: browse.php\n      inputs: { q: \"{{ .Keywords }}\", page: \"2\" }\n",
    )
}

#[test]
fn a_two_path_search_keeps_both_pages_in_order() {
    let measured = run_pages(
        &two_path_html_definition(),
        vec![html_page(CHECKED_ROWS), html_page(CHECKED_ROWS)],
    );
    assert_eq!(
        measured.requests,
        vec![
            "https://tracker.example.invalid/browse.php?q=synthetic".to_string(),
            "https://tracker.example.invalid/browse.php?page=2&q=synthetic".to_string(),
        ]
    );
    assert_eq!(measured.results.len(), 2 * CHECKED_ROWS);
    assert_html_results(&measured.results[..CHECKED_ROWS], CHECKED_ROWS);
    assert_html_results(&measured.results[CHECKED_ROWS..], CHECKED_ROWS);
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_two_path_html_search() {
    let page = html_page(MEASURED_ROWS);
    let bytes = page.len();
    let measured = run_pages(&two_path_html_definition(), vec![page.clone(), page]);
    report("html x2", 2 * bytes, &measured);
    assert_eq!(measured.results.len(), 2 * MEASURED_ROWS);
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_json_search() {
    let page = json_page(MEASURED_ROWS);
    let bytes = page.len();
    let measured = run(JSON_DEFINITION, page);
    report("json", bytes, &measured);
    assert_json_results(&measured.results, MEASURED_ROWS);
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_xml_search() {
    let page = xml_page(MEASURED_ROWS);
    let bytes = page.len();
    let measured = run(XML_DEFINITION, page);
    report("xml", bytes, &measured);
    assert_xml_results(&measured.results, MEASURED_ROWS);
}

/// Answers whose every row is matched and then skipped for want of a title.
fn skipped_rows_pages(rows: usize) -> [(&'static str, String, String); 3] {
    [
        (
            "html",
            HTML_DEFINITION.replace("table#torrents > tbody > tr:has(a.title)", "li"),
            format!("<html><body><ul>{}</ul></body></html>", "<li>".repeat(rows)),
        ),
        (
            "json",
            JSON_DEFINITION
                .replace(
                    "title: { selector: name }",
                    "title: { selector: name, optional: true }",
                )
                .replace(
                    "{ selector: category }",
                    "{ selector: category, optional: true }",
                )
                .replace("{ selector: info }", "{ selector: info, optional: true }")
                .replace("{ selector: link }", "{ selector: link, optional: true }")
                .replace("{ selector: hash }", "{ selector: hash, optional: true }")
                .replace("{ selector: size }", "{ selector: size, optional: true }")
                .replace(
                    "{ selector: seeders }",
                    "{ selector: seeders, optional: true }",
                )
                .replace(
                    "{ selector: leechers }",
                    "{ selector: leechers, optional: true }",
                )
                .replace("{ selector: added }", "{ selector: added, optional: true }"),
            format!("{{\"data\":[{}{{}}]}}", "{},".repeat(rows - 1)),
        ),
        (
            "xml",
            XML_DEFINITION.to_string(),
            format!("<rss><channel>{}</channel></rss>", "<item/>".repeat(rows)),
        ),
    ]
}

/// A release takes far more memory than a short row, so rows that give none
/// must not each have room set aside for one.
#[test]
fn rows_that_give_no_release_reserve_no_room_for_one() {
    const ROWS: usize = 2_000;
    let one_release_each = ROWS * std::mem::size_of::<PluginSearchResult>();
    for (label, definition, page) in skipped_rows_pages(ROWS) {
        let measured = run(&definition, page);
        assert_eq!(measured.results.len(), 0, "{label}");
        assert!(
            measured.peak_bytes < one_release_each,
            "{label}: {} bytes at the peak, {one_release_each} for a release per row",
            measured.peak_bytes
        );
    }
}

/// Rows whose title only another field supplies cannot be counted ahead; the
/// results grow instead.
#[test]
fn a_title_built_from_another_field_yields_every_row_exactly() {
    for (definition, page) in [
        (HTML_DEFINITION, html_page(CHECKED_ROWS)),
        (JSON_DEFINITION, json_page(CHECKED_ROWS)),
        (XML_DEFINITION, xml_page(CHECKED_ROWS)),
    ] {
        let title = definition
            .lines()
            .zip(definition.lines().skip(1))
            .find_map(|(line, next)| match line.trim() {
                "title:" => Some(format!("{line}\n{next}")),
                field if field.starts_with("title:") => Some(line.to_string()),
                _ => None,
            })
            .unwrap();
        let built = definition.replace(
            &title,
            &format!(
                "{}\n    title: {{ text: \"{{{{ .Result._name }}}}\" }}",
                title.replacen("title:", "_name:", 1)
            ),
        );
        let measured = run(&built, page);
        let titles = measured
            .results
            .iter()
            .map(|result| result.title.clone())
            .collect::<Vec<_>>();
        let expected = (0..CHECKED_ROWS)
            .map(|index| format!("Synthetic Release {index} 1080p"))
            .collect::<Vec<_>>();
        assert_eq!(titles, expected);
    }
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_skipped_rows() {
    for (label, definition, page) in skipped_rows_pages(MEASURED_ROWS) {
        let bytes = page.len();
        let measured = run(&definition, page);
        report(&format!("{label} skipped"), bytes, &measured);
        assert_eq!(measured.results.len(), 0);
    }
}

/// What loading the configured definition costs per call: the bundled-body
/// lookup, the YAML parse, and the compiled-IR JSON round trip, for the
/// largest bundled definition.
#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_definition_load() {
    let rows = crate::baked::index().unwrap();
    let largest = rows
        .iter()
        .max_by_key(|row| {
            crate::baked::definition_yaml(&row.id)
                .unwrap()
                .unwrap()
                .len()
        })
        .unwrap()
        .id
        .clone();
    let rounds = 50u32;
    let started = Instant::now();
    let mut yaml = String::new();
    for _ in 0..rounds {
        yaml = crate::baked::definition_yaml(&largest).unwrap().unwrap();
    }
    let lookup = started.elapsed() / rounds;
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let started = Instant::now();
    let mut definition = None;
    for _ in 0..rounds {
        definition = Some(parse_definition(&yaml).unwrap());
    }
    let parse = started.elapsed() / rounds;
    let parse_peak = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    let definition = definition.unwrap();
    let started = Instant::now();
    for _ in 0..rounds {
        let compiled = serde_json::to_string(&crate::definition::CompiledIr {
            ir_version: crate::definition::COMPILED_IR_VERSION,
            definition: definition.clone(),
        })
        .unwrap();
        std::hint::black_box(super::parse_compiled_ir(&compiled).unwrap());
    }
    let round_trip = started.elapsed() / rounds;
    eprintln!(
        "measure definition `{largest}`: yaml={} B lookup={:.3} ms parse={:.3} ms parse_peak={} B ir_round_trip={:.3} ms",
        yaml.len(),
        lookup.as_secs_f64() * 1000.0,
        parse.as_secs_f64() * 1000.0,
        parse_peak,
        round_trip.as_secs_f64() * 1000.0
    );
}

/// A JSON answer with repeated keys, escaped and non-BMP strings, numbers in
/// every form, rows keyed by id under `multiple`, and a `:contains` row
/// filter, read field by field.
#[test]
fn a_json_answer_reads_repeated_keys_escapes_and_numbers_exactly() {
    let definition = JSON_DEFINITION
        .replace(
            "    selector: data\n",
            "    selector: \"data:not(hidden):contains(keep)\"\n    attribute: byid\n    multiple: true\n",
        )
        .replace(
            "    category: { selector: category }\n",
            "    category: { selector: category }\n    description: { selector: notes }\n",
        );
    let body = r#"{"data": [
        {"tag": "keep", "byid": {
            "b": {"name": "Second \u00e9\ud83d\ude00 \"quoted\"", "name": "Second wins", "category": 2,
                  "info": "https://api.example.invalid/t/b", "link": "https://api.example.invalid/dl/b",
                  "size": 1.5e3, "seeders": 7, "leechers": 0, "notes": [1.0, null, "n"], "added": "2026-01-02T10:30:00Z"},
            "a": {"name": "First 😀", "category": 1, "info": "https://api.example.invalid/t/a",
                  "link": "https://api.example.invalid/dl/a", "size": 2048, "seeders": 3,
                  "leechers": 1, "notes": {"z": 1, "y": true}, "added": "2026-01-02T10:30:00Z"},
            "b": {"name": "Second, last value", "category": 2, "info": "https://api.example.invalid/t/b2",
                  "link": "https://api.example.invalid/dl/b2", "size": 1e2, "seeders": 9,
                  "leechers": 2, "notes": "plain", "added": "2026-01-02T10:30:00Z"}
        }},
        {"tag": "keep", "hidden": true, "byid": {"c": {"name": "Hidden", "link": "https://api.example.invalid/dl/c"}}},
        {"tag": "drop", "byid": {"d": {"name": "Dropped", "link": "https://api.example.invalid/dl/d"}}}
    ]}"#;
    let measured = run(&definition, body.to_string());
    let read = measured
        .results
        .iter()
        .map(|result| {
            (
                result.title.as_str(),
                result.download_url.as_deref(),
                result.size_bytes,
                result.seeders,
                result
                    .provider_extra
                    .get("description")
                    .and_then(serde_json::Value::as_str),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        read,
        [
            (
                "Second, last value",
                Some("https://api.example.invalid/dl/b2"),
                Some(100),
                Some(9),
                Some("plain"),
            ),
            (
                "First 😀",
                Some("https://api.example.invalid/dl/a"),
                Some(2048),
                Some(3),
                Some(r#"{"z":1,"y":true}"#),
            ),
        ]
    );
}

#[test]
fn an_invalid_json_answer_fails_with_the_decoder_s_reason() {
    let definition = parse_definition(JSON_DEFINITION).unwrap();
    for (body, reason) in [
        (
            r#"{"data": ["\udc00"]}"#,
            "invalid JSON search response: lone leading surrogate in hex escape at line 1 column 17",
        ),
        (
            r#"{"data": [1e400]}"#,
            "invalid JSON search response: number out of range at line 1 column 15",
        ),
        (
            r#"{"data": []} trailing"#,
            "invalid JSON search response: trailing characters at line 1 column 14",
        ),
    ] {
        let error =
            super::parse_json_results(&definition, body, &mut super::Variables::new()).unwrap_err();
        assert_eq!(error, reason);
    }
}

/// Node kinds of a parsed page: count and the text, comment or attribute
/// bytes each kind carries.
#[derive(Default, Debug)]
struct NodeCensus {
    elements: usize,
    attributes: usize,
    attribute_bytes: usize,
    text: usize,
    text_bytes: usize,
    whitespace_text: usize,
    whitespace_bytes: usize,
    comments: usize,
    comment_bytes: usize,
    doctypes: usize,
    other: usize,
}

fn census(document: &scraper::Html) -> NodeCensus {
    let mut census = NodeCensus::default();
    for node in document.tree.nodes() {
        match node.value() {
            scraper::Node::Element(element) => {
                census.elements += 1;
                for (name, value) in element.attrs() {
                    census.attributes += 1;
                    census.attribute_bytes += name.len() + value.len();
                }
            }
            scraper::Node::Text(text) if text.trim().is_empty() => {
                census.whitespace_text += 1;
                census.whitespace_bytes += text.len();
            }
            scraper::Node::Text(text) => {
                census.text += 1;
                census.text_bytes += text.len();
            }
            scraper::Node::Comment(comment) => {
                census.comments += 1;
                census.comment_bytes += comment.len();
            }
            scraper::Node::Doctype(_) => census.doctypes += 1,
            _ => census.other += 1,
        }
    }
    census
}

/// Heap the parsed tree of `page` holds while alive.
fn tree_heap(page: &str) -> (usize, NodeCensus) {
    let before = LIVE.load(Ordering::Relaxed);
    let document = scraper::Html::parse_document(page);
    let held = LIVE.load(Ordering::Relaxed).saturating_sub(before);
    let counted = census(&document);
    drop(document);
    (held, counted)
}

fn pretty(page: &str) -> String {
    page.replace("><", ">\n            <")
}

fn div_page(rows: usize) -> String {
    let mut page = String::from(
        "<!DOCTYPE html>\n<html>\n  <head>\n    <title>Browse</title>\n  </head>\n  <body>\n    <div id=\"results\">\n",
    );
    for index in 0..rows {
        page.push_str(&format!(
            "      <div class=\"torrent\" data-id=\"{index}\">\n        <div class=\"cat\"><a href=\"browse.php?cat={}\">Movies</a></div>\n        <div class=\"name\">\n          <a class=\"title\" href=\"details.php?id={index}\">Synthetic Release {index} 1080p</a>\n        </div>\n        <div class=\"stats\">\n          <span class=\"size\">1.5 GB</span>\n          <span class=\"seeders\">{}</span>\n          <span class=\"leechers\">{}</span>\n        </div>\n        <a class=\"dl\" href=\"download.php?id={index}\">DL</a>\n      </div>\n",
            index % 2 + 1,
            index % 100,
            index % 7
        ));
    }
    page.push_str("    </div>\n  </body>\n</html>\n");
    page
}

fn scripted_page(rows: usize) -> String {
    let script = format!(
        "<script>{}</script>",
        "var synthetic = [1, 2, 3]; // padding\n".repeat(1_000)
    );
    let mut page = html_page(rows).replacen("</head>", &format!("{script}{script}</head>"), 1);
    page = page.replace(
        "<tr><td class=cat>",
        "<!-- synthetic row comment --><tr><td class=cat>",
    );
    page.replace("</body>", &format!("{script}{script}{script}</body>"))
}

fn strip_whitespace_text(page: &str) -> String {
    let mut stripped = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(close) = rest.find('>') {
        stripped.push_str(&rest[..=close]);
        rest = &rest[close + 1..];
        let gap = rest.find('<').unwrap_or(rest.len());
        if !rest[..gap].trim().is_empty() {
            stripped.push_str(&rest[..gap]);
        }
        rest = &rest[gap..];
    }
    stripped.push_str(rest);
    stripped
}

fn strip_comments(page: &str) -> String {
    let mut stripped = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(open) = rest.find("<!--") {
        stripped.push_str(&rest[..open]);
        rest = rest[open..]
            .find("-->")
            .map_or("", |close| &rest[open + close + 3..]);
    }
    stripped.push_str(rest);
    stripped
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_html_node_kinds() {
    for (label, page) in [
        ("table", html_page(MEASURED_ROWS)),
        ("table pretty", pretty(&html_page(MEASURED_ROWS))),
        ("div", div_page(MEASURED_ROWS)),
        ("scripts+comments", scripted_page(MEASURED_ROWS)),
    ] {
        let (held, counted) = tree_heap(&page);
        let (no_whitespace, _) = tree_heap(&strip_whitespace_text(&page));
        let (no_comments, _) = tree_heap(&strip_comments(&page));
        let (neither, _) = tree_heap(&strip_comments(&strip_whitespace_text(&page)));
        eprintln!(
            "measure tree {label}: body={} B tree={held} B without_whitespace_text={no_whitespace} B without_comments={no_comments} B without_both={neither} B {counted:?}",
            page.len()
        );
    }
}
