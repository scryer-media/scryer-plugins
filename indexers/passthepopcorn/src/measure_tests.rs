//! Peak heap and time of reading one large synthetic PassThePopcorn answer.
//! Ignored by default; run with
//! `cargo nextest run --locked --cargo-profile release --run-ignored only measure_ --no-capture`.

use scryer_plugin_measure::measure;

use super::*;

pub(crate) fn answer(movies: usize, torrents_per_movie: usize) -> String {
    let mut body = String::from(
        r#"{"TotalResults":"50","Page":"1","AuthKey":"authkey","PassKey":"passkey","Movies":["#,
    );
    for movie in 0..movies {
        if movie > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            r#"{{"Title":"Synthetic Movie {movie}","Year":"2016","ImdbId":"{:07}","ReleaseDate":"2016-10-08","GroupId":"{}","Cover":"https://ptpimg.example.invalid/{movie}.jpg","Tags":["comedy","drama"],"Directors":[{{"Name":"Synthetic Director","Id":"1043525"}}],"TotalLeechers":2,"TotalSeeders":59,"TotalSnatched":268,"MaxSize":1916523989,"LastUploadTime":"2017-01-23 02:19:53","Torrents":["#,
            4_000_000 + movie,
            100_000 + movie
        ));
        for torrent in 0..torrents_per_movie {
            if torrent > 0 {
                body.push(',');
            }
            let id = movie * torrents_per_movie + torrent + 1;
            body.push_str(&format!(
                r#"{{"Id":{id},"Quality":"High Definition","Source":"Blu-ray","Container":"MKV","Codec":"x264","Resolution":"1080p","VersionAttributes":[],"Scene":{},"Size":"{}","UploadTime":"2017-01-23 02:19:53","RemasterTitle":"Dolby Atmos","Snatched":"143","Seeders":"{}","Leechers":"0","ReleaseName":"Synthetic.Movie.{movie}.2016.1080p.BluRay.x264-GRP{torrent}","ReleaseGroup":"GRP","Checked":true,"GoldenPopcorn":{},"FreeleechType":"Freeleech","InfoHash":"{id:040X}"}}"#,
                torrent % 2 == 0,
                1_881_562_802 + id,
                id % 50,
                torrent == 0
            ));
        }
        body.push_str("]}");
    }
    body.push_str("]}");
    body
}

#[test]
#[ignore = "measurement; run explicitly in release"]
fn measure_passthepopcorn_answer() {
    let config = tests::config();
    for (movies, torrents) in [(50, 1), (50, 10), (1_000, 5)] {
        let body = answer(movies, torrents);
        let (results, peak, time) = measure(5, || {
            response_rows(&config, &Document::from_text(&body), false)
                .expect("answer parses")
                .filter_map(|row| row.expect("row reads"))
                .count()
        });
        eprintln!(
            "measure passthepopcorn movies={movies} torrents={torrents} body={} B results={} peak_heap={peak} B time={:.2} ms",
            body.len(),
            results,
            time.as_secs_f64() * 1000.0
        );
    }
}
