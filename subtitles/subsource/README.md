# SubSource Subtitles

A catalog subtitle provider for SubSource's API at https://api.subsource.net/api/v1, for movies and TV episodes.

## Configure in Scryer

**api_key** is required and comes from a SubSource account. It is sent in the `X-API-Key` header. Validation runs a small title search.

## Search and download behavior

Titles are found by IMDb ID, or by name when SubSource has no match for the ID. Episode searches look up the season, then keep the subtitles whose release names name the requested episode, plus season packs. Every page SubSource reports is read, up to 50 pages. Forced and hearing-impaired flags come from SubSource's own fields.

Subtitles arrive as ZIP or RAR archives, which are returned unopened for Scryer's normal archive handling. SubSource limits requests per minute, hour and day for each key. The provider waits out a limit that resets within a minute and retries once. Longer limits are returned to Scryer as `quota_exceeded` with the reset delay. A rejected key is reported as `invalid_api_key`.
