//! Peak heap and time of reading one large synthetic deluge answer.
//! Ignored by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_measure::measure;

use super::*;

pub(crate) fn answer(torrents: usize) -> String {
    let mut body = String::from(
        r#"{"id":1,"error":null,"result":{"connected":true,"filters":{},"stats":{"upload_rate":0},"torrents":{"#,
    );
    for id in 0..torrents {
        if id > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#""{:040x}":{{"hash":"{:040x}","name":"Synthetic.Show.S01E{:02}.1080p.WEB.h264-GRP","state":"Seeding","progress":100.0,"eta":0,"message":"OK","is_finished":true,"save_path":"/downloads/complete","total_size":{},"total_done":{},"total_uploaded":{},"download_payload_rate":0,"upload_payload_rate":1024,"time_added":1700000000.5,"completed_time":1700003600.25,"seeding_time":3600,"ratio":1.25,"is_auto_managed":true,"stop_at_ratio":false,"stop_ratio":2.0,"remove_at_ratio":false,"label":"tv-sonarr","num_files":3}}"#,
            id + 1,
            id + 1,
            id % 100,
            1_500_000_000 + id,
            1_500_000_000 + id,
            id * 3
        ));
    }
    body.push_str("}}}");
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_deluge() {
    for rows in [100, 5_000] {
        let body = answer(rows);
        let wire = tests::answer(200, &body);
        let (read, peak, time) = measure(5, || {
            finish_call::<UpdateUiResult>(
                &tests::test_config(),
                "web.update_ui",
                RpcBody::new("web.update_ui", [(); 0], None).expect("request writes"),
                &wire,
            )
            .expect("answer reads")
            .expect("listing reads")
            .torrents
            .len()
        });
        eprintln!(
            "measure deluge rows={rows} body={} B read={} peak_heap={peak} B time={:.2} ms",
            body.len(),
            read,
            time.as_secs_f64() * 1000.0
        );
    }
}
