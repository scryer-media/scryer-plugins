# Legendas.net Subtitles

A catalog subtitle provider for movies and TV episodes from Legendas.net, which lists Brazilian Portuguese (`pob`) subtitles through its API at https://legendas.net/api/v1.

## Configure in Scryer

**email** and **password** are required: the login of a Legendas.net account. They are exchanged for an access token, which is kept and renewed when Legendas.net refuses it. Validation logs in.

## Search and download behavior

Searches run only when Brazilian Portuguese is requested. They use the movie's or series' TMDB ID, or the title when there is no TMDB ID, and for episodes the season and episode number. A result naming a different season or episode is dropped. Subtitles whose note mentions forced or foreign parts are marked as forced. The release name is used as release info and the uploader is shown.

Files are downloaded from their legendas.net path with the access token. Archives are returned unopened for Scryer's normal archive handling. HTTP 429 on a search starts a cooldown from the `Retry-After` header, or one minute without one. HTTP 429 on a download, the daily download limit, is reported as `quota_exceeded` with a one-hour cooldown unless `Retry-After` says otherwise.
