# Generic Webhook

Sends each Scryer notification as one HTTP request to an endpoint you choose. The request method, body format, authentication and headers are configurable, and the body can be replaced with a template.

Which events a webhook receives is chosen in Scryer, on the notification channel.

## Settings

Only the URL is required. With nothing else set, the plugin sends a `POST` with a JSON body and no authentication.

| Setting | Default | Purpose |
| --- | --- | --- |
| `webhook_url` | | The `http` or `https` URL to send to, up to 8 KiB. |
| `method` | `POST` | `POST`, `PUT` or `PATCH`. |
| `content_type` | `application/json` | `application/json`, `application/x-www-form-urlencoded` or `text/plain`. |
| `auth_type` | `none` | `none`, `basic`, `bearer` or `header`. |
| `auth_username` | | Username for `basic`. Must not contain a colon. |
| `auth_password` | | Password for `basic`. Stored as a secret. May be empty. |
| `auth_token` | | Token for `bearer`, without the word `Bearer`. Stored as a secret. |
| `auth_header_name` | | Header name for `header`, for example `X-Api-Key`. |
| `auth_header_value` | | Header value for `header`. Stored as a secret. |
| `custom_headers` | | Extra headers, one `Header-Name: value` per line, up to 32. |
| `body_template` | | Replaces the standard body. See [Body template](#body-template). |
| `accepted_statuses` | any 2xx | The status codes that count as delivered, separated by commas, for example `200, 202`. The list replaces the default. |

The settings are checked before every request, including the test notification. A setting that cannot be used stops the delivery with an error that names it.

### Authentication

- **`basic`** sends `Authorization: Basic …` from the username and password.
- **`bearer`** sends `Authorization: Bearer …` with the token.
- **`header`** sends the named header with the secret value. Use `Authorization` as the name for any other scheme.

Put credentials in these settings, not in the URL. A URL that contains a username or password is still sent as written while `auth_type` is `none`, and is refused with any other `auth_type`.

### Custom headers

Values are ASCII and are not stored as secrets; use `auth_type` `header` for a secret one. A custom `User-Agent` or `Content-Type` replaces the plugin's own. Changing `Content-Type` changes the header only: the body still follows the `content_type` setting.

These cannot be set as custom headers: `Authorization`, `Connection`, `Content-Length`, `Expect`, `Host`, `Keep-Alive`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, `Webhook-Id`, `Webhook-Signature`, `Webhook-Timestamp`, and any name that starts with `Proxy-`.

## Standard body

- **`application/json`**: Scryer's structured event. `event_type`, `summary_title`, `summary_message` and `app` are always present. Blocks such as `title`, `episode`, `release`, `download`, `import`, `file`, `health` and `media_request` are present when the event has them. A `title_moved` event carries a `title_move` block with the source and destination library and path and whether the move finished with warnings.
- **`application/x-www-form-urlencoded`**: the fields `event_type`, `event_id`, `occurred_at`, `severity`, `is_test`, `summary_title`, `summary_message` and `payload`, which is the whole structured event as JSON. A field the event does not have is left out.
- **`text/plain`**: one line, `[event_type] summary_title: summary_message`.

A test notification has the event type `test` and `is_test` set to `true`. It goes through the same authentication, headers and template as any other.

`event_id` is the same each time Scryer sends the same event, so a receiver can use it to ignore a repeat. A test notification has none.

## Body template

A template is text with placeholders written as `{{name}}`. There is nothing else to it: no conditions, loops or functions. `{{` always starts a placeholder. A template can be up to 32 KiB with up to 256 placeholders, and the finished body up to 4 MiB.

Each value is escaped for the place it is in, depending on `content_type`:

- **`application/json`**: the template must be valid JSON. Inside quotes, a placeholder becomes escaped text. Without quotes, it becomes a whole JSON value: text in quotes, a number, `true` or `false`, or `null` when the event does not have it.
- **`application/x-www-form-urlencoded`**: write one `name=value` per line. The plugin encodes the names and values and joins the lines; do not encode them yourself.
- **`text/plain`**: values are inserted as they are.

Except for a JSON value without quotes, a placeholder the event does not have becomes empty text.

| Placeholder | Value |
| --- | --- |
| `event_type` | The event, for example `grab` or `import_complete`. |
| `event_id` | The event's id. |
| `occurred_at` | When it happened. |
| `severity` | `info`, `warning` or `error`. |
| `is_test` | `true` for a test notification. |
| `summary_title` | A short headline. |
| `summary_message` | A sentence about the event. |
| `app_name` | The application's name. |
| `app_version` | The application's version. |
| `title_id` | The title's id in Scryer. |
| `title_name` | The title's name. |
| `title_facet` | The kind of title. |
| `title_year` | The title's year, a number. |
| `title_path` | The title's folder. |
| `title_overview` | The title's description. |
| `title_poster_url` | The title's poster. |
| `imdb_id` | The title's IMDb id. |
| `tmdb_id` | The title's TMDB id. |
| `tvdb_id` | The title's TVDB id. |
| `episode_display` | The episode's label. |
| `episode_title` | The episode's title. |
| `season_number` | The season. |
| `episode_number` | The episode's number. |
| `release_title` | The release's name. |
| `release_quality` | The release's quality. |
| `release_group` | The release's group. |
| `release_indexer` | The indexer the release came from. |
| `download_id` | The download's id. |
| `download_client` | The download client's name. |
| `download_size_bytes` | The download's size, a number. |
| `import_source_path` | Where an import came from. |
| `import_dest_path` | Where an import went. |
| `file_path` | The media file. |
| `health_status` | The status of a health event. |
| `health_message` | The message of a health event. |
| `health_code` | The code of a health event. |
| `quality_profile` | The quality profile's name. |
| `payload` | The whole structured event as JSON. |

For an event about several episodes or files, a placeholder describes the first one.

### Examples

A Slack-compatible body:

```json
{"text": "*{{summary_title}}*\n{{summary_message}}"}
```

A Discord-compatible body:

```json
{"username": "Scryer", "content": "**{{summary_title}}**\n{{summary_message}}"}
```

The structured event inside an envelope of your own:

```json
{"source": "scryer", "id": {{event_id}}, "year": {{title_year}}, "event": {{payload}}}
```

## Delivery and errors

A delivery succeeds when the endpoint answers with an accepted status; the content of the answer is ignored. Scryer allows 30 seconds for the whole delivery.

Scryer follows redirects. A `301` or `302` answer to a `POST`, and any `303`, is followed with a `GET` without the body, so configure the endpoint's final URL.

An error states the status, content type and length of the answer, never its content.

| Code | Meaning | Worth sending again |
| --- | --- | --- |
| `invalid_config` | A setting is missing or cannot be used. The message names it. | After correcting it |
| `auth_failed` | The endpoint answered 401 or 403. | After correcting the credentials |
| `endpoint_not_found` | The endpoint answered 404 or 410. | After correcting the URL |
| `rate_limited` | The endpoint answered 429. A `Retry-After` in seconds is passed on. | Yes, after the delay |
| `upstream_unavailable` | The endpoint answered 5xx, or could not be reached. | Yes |
| `temporary` | The request timed out, or the endpoint answered 408. | Yes |
| `tls_error` | A secure connection could not be established. | After correcting the certificate |
| `permanent` | The endpoint answered with any other status that is not accepted, or the body was too large. | No |

Requests are not signed. To let the receiver check where a request comes from, use an `https` URL and one of the authentication types.
