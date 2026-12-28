//! Peak heap and time of reading one large synthetic FileList answer.
//! Ignored by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_measure::measure;

use super::*;

pub(crate) fn answer(rows: usize) -> String {
    let mut body = String::from("[");
    for row in 0..rows {
        if row > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"id":{},"name":"Synthetic.Show.S01E{:02}.1080p.WEB-DL.x264-GRP","imdb":"tt{:07}","freeleech":{},"upload_date":"2019-01-22 22:20:19","download_link":"https://filelist.example.invalid/download.php?id={}&passkey=somepass","size":{},"internal":0,"moderated":1,"category":"Seriale HD","seeders":"{}","leechers":{},"times_completed":11,"comments":0,"files":3,"small_description":"Drama, Thriller"}}"#,
            row + 1,
            row % 100,
            1_000_000 + row,
            row % 2,
            row + 1,
            830_512_414 + row,
            row % 40,
            row % 7
        ));
    }
    body.push(']');
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_filelist_answer() {
    let config = tests::test_config();
    for rows in [100, 5_000] {
        let body = answer(rows);
        let (results, peak, time) = measure(5, || {
            response_rows(&config, &Document::from_text(&body))
                .expect("answer parses")
                .filter_map(|row| row.expect("row reads"))
                .count()
        });
        eprintln!(
            "measure filelist rows={rows} body={} B results={} peak_heap={peak} B time={:.2} ms",
            body.len(),
            results,
            time.as_secs_f64() * 1000.0
        );
    }
}
