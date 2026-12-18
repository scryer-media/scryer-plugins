# BetaSeries Subtitles

A catalog subtitle provider for TV episodes from BetaSeries, which lists French (`VF`) and original-language English (`VO`) subtitles through its API at https://api.betaseries.com.

## Configure in Scryer

**api_key** is required: the key of an application registered on a BetaSeries account. It is sent in the `X-BetaSeries-Key` header. Validation asks for a known episode.

## Search and download behavior

Episode searches need the series' TVDB ID, a season and an episode number. A listing is used only when it is the requested episode of that series. Subtitles from sources whose files are no longer served are skipped. The source name is shown as the uploader, and the file name is used as release info.

Files are downloaded from their betaseries.com link, which redirects to BetaSeries' file host. ZIP archives are returned unopened for Scryer's normal archive handling. BetaSeries error 1001 is reported as `invalid_api_key`, and error 4001, an unknown series, as no results. HTTP 429 responses start a cooldown from the `Retry-After` header.
