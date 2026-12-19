# Subs.ro Subtitles

A catalog subtitle provider for movies and TV episodes from Subs.ro, which lists Romanian subtitles and subtitles in English, Italian, French, German, Hungarian, Greek, Portuguese and Spanish through its API at https://api.subs.ro.

## Configure in Scryer

**api_key** is required: an API key generated in a Subs.ro account. It is sent in the `X-Subs-Api-Key` header. Each key has a daily request quota. Validation reads the key's quota.

## Search and download behavior

Searches look up the movie's or series' IMDb ID, or its TMDB ID when there is no IMDb ID, once for each requested language. For episodes, movie listings are skipped, and a result is dropped when its title or release names a different season or episode.

Files are downloaded through the API's download endpoint. ZIP and RAR archives are returned unopened for Scryer's normal archive handling. HTTP 401 is reported as `invalid_api_key`. HTTP 429 is reported as `quota_exceeded` and starts a cooldown from the `Retry-After` header, or one hour without one.
