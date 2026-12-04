# PassThePopcorn Indexer

Scryer WASM plugin for PassThePopcorn (`passthepopcorn.me`), developed against Prowlarr's `PassThePopcorn` indexer definition and PassThePopcorn's official API documentation (`wiki.php?action=article&id=91`).

## Configuration

| Field | Type | Required | Default | Description |
|---|---|---|---|---|
| `base_url` | ConnectionUrl | Yes | `https://passthepopcorn.me` | PassThePopcorn base URL |
| `api_user` | Password | Yes | — | PassThePopcorn API User (`ApiUser` header) from **Profile -> Security** |
| `api_key` | Password | Yes | — | PassThePopcorn API Key (`ApiKey` header) from **Profile -> Security** |
| `freeleech_only` | Bool | No | `false` | Search freeleech torrents only (`freetorrent=1`; keeps Freeleech and Neutral Leech torrents; note: PTP restricts `freetorrent` to Power User+ and Donors) |
| `golden_popcorn_only` | Bool | No | `false` | Search Golden Popcorn torrents only (`scene=2`) |
| `boost_golden_popcorn` | Bool | No | `true` | Boost Golden Popcorn release scores (`+350` via bundled `ptp_golden_popcorn_bonus` scoring policy) |
| `boost_checked_releases` | Bool | No | `true` | Boost staff-checked release scores (`+100` via bundled `ptp_checked_release_bonus` scoring policy) |
| `minimum_seeders` | Number | No | `1` | Minimum seeders preference for host-side release decisions |
| `seed_ratio` | Number | No | — | Optional minimum seed ratio override |
| `seed_time_minutes` | Number | No | — | Optional minimum seed time in minutes |
