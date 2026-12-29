//! Peak heap and time of reading one large synthetic HDBits answer. Ignored
//! by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_measure::measure;

use super::*;

pub(crate) fn answer(rows: usize) -> String {
    let mut body = String::from(r#"{"status":0,"data":["#);
    for index in 0..rows {
        if index > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"id":{index},"hash":"{index:040X}","leechers":{},"seeders":{},"name":"Synthetic Show S01E{:02} 1080p WEB-DL DD5.1 H.264-GRP","times_completed":49,"size":1718009717,"utadded":1428179446,"added":"2015-04-04T20:30:46+0000","comments":0,"numfiles":1,"filename":"Synthetic.Show.S01E{:02}.1080p.WEB-DL.DD5.1.H.264-GRP.torrent","freeleech":"no","type_category":2,"type_codec":1,"type_medium":6,"type_origin":0,"type_exclusive":0,"username":"uploader","owner":1107944,"tvdb":{{"id":78901,"season":1,"episode":{}}},"imdb":{{"id":1234567,"englishtitle":"Synthetic Show","originaltitle":"Synthetic Show","year":2015,"genres":["Drama","Mystery"],"rating":7.9}}}}"#,
            index % 7,
            index % 100,
            index % 100,
            index % 100,
            index % 100
        ));
    }
    body.push_str("]}");
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_hdbits_answer() {
    let config = tests::config();
    for rows in [100, 5_000] {
        let body = answer(rows);
        let (results, peak, time) = measure(5, || {
            response_rows(&config, &Document::from_text(&body), false)
                .expect("answer parses")
                .filter_map(|row| row.expect("row reads"))
                .count()
        });
        eprintln!(
            "measure hdbits rows={rows} body={} B results={} peak_heap={peak} B time={:.2} ms",
            body.len(),
            results,
            time.as_secs_f64() * 1000.0
        );
    }
}
