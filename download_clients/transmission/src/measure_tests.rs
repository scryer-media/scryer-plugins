//! Peak heap and time of reading one large synthetic transmission answer.
//! Ignored by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_json::measure::measure;

use super::*;

pub(crate) fn answer(torrents: usize) -> String {
    let mut body = String::from(r#"{"arguments":{"torrents":["#);
    for id in 0..torrents {
        if id > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"addedDate":1700000000,"doneDate":1700003600,"downloadDir":"/downloads/complete/tv","downloadedEver":{},"errorString":"","eta":-1,"file-count":3,"hashString":"{:040x}","id":{},"isFinished":false,"isPrivate":true,"labels":["tv-sonarr"],"leftUntilDone":0,"name":"Synthetic.Show.S01E{:02}.1080p.WEB.h264-GRP","rateDownload":0,"rateUpload":1024,"secondsSeeding":3600,"seedIdleLimit":30,"seedIdleMode":0,"seedRatioLimit":2.0,"seedRatioMode":0,"status":6,"totalSize":{},"uploadedEver":{}}}"#,
            1_500_000_000 + id,
            id + 1,
            id + 1,
            id % 100,
            1_500_000_000 + id,
            id * 3
        ));
    }
    body.push_str(r#"]},"result":"success"}"#);
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_transmission() {
    for rows in [100, 5_000] {
        let body = answer(rows);
        let wire = tests::answer(200, &body);
        let (read, peak, time) = measure(5, || read_torrents(&wire).expect("answer reads").len());
        eprintln!(
            "measure transmission rows={rows} body={} B read={} peak_heap={peak} B time={:.2} ms",
            body.len(),
            read,
            time.as_secs_f64() * 1000.0
        );
    }
}
