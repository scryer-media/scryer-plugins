# Subvault Subtitles

A catalog subtitle provider for TV episodes from Subvault (formerly Gestdown), which serves the Addic7ed catalog through a public API at https://api.subvault.tv.

## Configure in Scryer

The provider has no settings and needs no account or key. Validation looks up a known series by its TVDB ID.

## Search and download behavior

Episode searches need a season and an episode number. The show is found by its TVDB ID, or by an exact title match when Subvault has no entry for the ID. Each requested language is queried separately. Incomplete subtitles are skipped, and hearing-impaired flags and release versions are carried into the candidates.

The selected subtitle is downloaded as served, as a single file or a season-pack ZIP that Scryer's normal archive handling opens. Requests are paced below Subvault's per-address limit. HTTP 429 responses start a shared cooldown from the `Retry-After` header and are returned to Scryer with that delay.
