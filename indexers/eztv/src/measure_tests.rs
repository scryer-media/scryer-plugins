//! Peak heap and time of reading one full synthetic EZTV page.
//! Ignored by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_measure::measure;

use super::*;

pub(crate) fn answer(rows: usize) -> String {
    let mut body = format!(
        r#"{{"imdb_id":"0012345","torrents_count":{rows},"limit":100,"page":1,"torrents":["#
    );
    for row in 0..rows {
        if row > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"id":{},"hash":"{:040x}","filename":"Example.Series.S01E{:02}.1080p.WEB.H264-GRP[eztv].mkv","episode_url":"https://eztv.example.invalid/ep/{}/","torrent_url":"https://eztv.example.invalid/torrents/{}.torrent","magnet_url":"magnet:?xt=urn:btih:{:040x}&dn=Example.Series&tr=udp%3A%2F%2Ftracker.example.invalid%3A1337","title":"Example Series S01E{:02} 1080p WEB H264-GRP EZTV","imdb_id":"12345","season":"1","episode":"{}","small_screenshot":"//ezimg.example.invalid/s.jpg","large_screenshot":"//ezimg.example.invalid/l.jpg","seeds":{},"peers":7,"date_released_unix":1793656694,"size_bytes":"439434266"}}"#,
            row + 1,
            row + 1,
            row % 100,
            row,
            row,
            row + 1,
            row % 100,
            row % 100,
            row % 40
        ));
    }
    body.push_str("]}");
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_eztv_page() {
    let body = answer(100);
    let (rows, peak, time) = measure(5, || {
        let body = Document::new(body.as_bytes());
        let page = parse_page(&body, false).expect("page parses");
        page.rows
            .iter()
            .filter_map(|row| map_row(&row.expect("row decodes")))
            .count()
    });
    eprintln!(
        "measure eztv rows=100 body={} B results={rows} peak_heap={peak} B time={:.3} ms",
        body.len(),
        time.as_secs_f64() * 1000.0
    );
}
