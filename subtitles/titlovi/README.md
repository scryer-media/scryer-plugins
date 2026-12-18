# Titlovi Subtitles

A catalog subtitle provider for movies and TV episodes from Titlovi, which lists Serbian, Croatian, Bosnian, Slovenian, Macedonian and English subtitles through the API at https://kodi.titlovi.com.

## Configure in Scryer

**username** and **password** are required: the login of a Titlovi account. They are exchanged for a token, which is kept until shortly before it expires or until Titlovi refuses it, then renewed. Validation logs in.

## Search and download behavior

Searches send the title, the requested languages, the IMDb ID and, for episodes, the season, and read up to three pages of results. For episodes, a result is kept when it is the requested episode of that season, or a season pack for it. Serbian is requested in Latin script (`Srpski`); Titlovi's separate Cyrillic listings are not offered.

Files are downloaded from their titlovi.com link. ZIP and RAR archives are returned unopened for Scryer's normal archive handling. HTTP 401 and 403 responses are reported as an authentication failure, and HTTP 429 responses start a cooldown from the `Retry-After` header, or five minutes without one.
