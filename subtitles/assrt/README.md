# Assrt Subtitles

A catalog subtitle provider for movies and TV episodes from Assrt, which lists Simplified Chinese, Traditional Chinese and English subtitles through its API at https://api.assrt.net.

## Configure in Scryer

**api_token** is required: the API token of an Assrt account. It is sent in the `Authorization: Bearer` header. Validation reads the account's quota.

**requests_per_minute** is optional and defaults to 20, Assrt's standard quota. Requests are spaced to stay within it.

## Search and download behavior

Searches use the title and `SxxEyy` for episodes, or the title and year for movies, with punctuation removed. Up to three titles are tried, the main title first, until one returns results. When an episode has no results of its own, the bare title is searched for season packs, and a pack is kept only when its season matches. Results naming a different episode are dropped, and a result whose name states no episode is listed without being counted as that episode.

Languages come from Assrt's language flags: `chs` as Simplified Chinese (`zho`), `cht` as Traditional Chinese (`zht`), and `eng` as English. A bilingual result appears once per requested language it carries.

A download first reads the subtitle's detail, then fetches its link on an assrt.net host without the token. Archives are returned unopened for Scryer's normal archive handling. Assrt status 20001 is reported as `invalid_api_key`, and status 30900, the quota being spent, as a rate limit with a one-minute cooldown.
