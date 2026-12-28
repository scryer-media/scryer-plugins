//! The facts of a notification a body template can name.

use std::borrow::Cow;

use scryer_plugin_pdk::json::{self, JsonError};
use scryer_plugin_sdk::{
    PluginNotificationEpisode, PluginNotificationExternalIds, PluginNotificationRequest,
};

/// One placeholder's value for one notification.
#[derive(Debug, PartialEq)]
pub enum Value<'a> {
    Text(Cow<'a, str>),
    Integer(i64),
    Bool(bool),
    /// A whole JSON document.
    Json(String),
    /// The notification does not carry it.
    Absent,
}

/// Declares the closed set of placeholders with the name of each.
macro_rules! placeholders {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Placeholder {
            $($variant,)+
        }

        impl Placeholder {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The name a template writes. Saved templates hold it.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

placeholders! {
    EventType => "event_type",
    EventId => "event_id",
    OccurredAt => "occurred_at",
    Severity => "severity",
    IsTest => "is_test",
    SummaryTitle => "summary_title",
    SummaryMessage => "summary_message",
    AppName => "app_name",
    AppVersion => "app_version",
    TitleId => "title_id",
    TitleName => "title_name",
    TitleFacet => "title_facet",
    TitleYear => "title_year",
    TitlePath => "title_path",
    TitleOverview => "title_overview",
    TitlePosterUrl => "title_poster_url",
    ImdbId => "imdb_id",
    TmdbId => "tmdb_id",
    TvdbId => "tvdb_id",
    EpisodeDisplay => "episode_display",
    EpisodeTitle => "episode_title",
    SeasonNumber => "season_number",
    EpisodeNumber => "episode_number",
    ReleaseTitle => "release_title",
    ReleaseQuality => "release_quality",
    ReleaseGroup => "release_group",
    ReleaseIndexer => "release_indexer",
    DownloadId => "download_id",
    DownloadClient => "download_client",
    DownloadSizeBytes => "download_size_bytes",
    ImportSourcePath => "import_source_path",
    ImportDestPath => "import_dest_path",
    FilePath => "file_path",
    HealthStatus => "health_status",
    HealthMessage => "health_message",
    HealthCode => "health_code",
    QualityProfile => "quality_profile",
    Payload => "payload",
}

impl Placeholder {
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|placeholder| placeholder.name() == name)
    }

    pub fn value(self, request: &PluginNotificationRequest) -> Result<Value<'_>, JsonError> {
        let title = request.title.as_ref();
        let episode = episode(request);
        let release = request.release.as_ref();
        let download = request.download.as_ref();
        let import = request.import.as_ref();
        let health = request.health.as_ref();
        Ok(match self {
            Self::EventType => borrowed(request.event_type.as_str()),
            Self::EventId => optional(request.event_id.as_deref()),
            Self::OccurredAt => optional(request.occurred_at.as_deref()),
            Self::Severity => optional(request.severity.map(|severity| severity.as_str())),
            Self::IsTest => Value::Bool(request.is_test),
            Self::SummaryTitle => borrowed(&request.summary_title),
            Self::SummaryMessage => borrowed(&request.summary_message),
            Self::AppName => borrowed(&request.app.name),
            Self::AppVersion => borrowed(&request.app.version),
            Self::TitleId => optional(title.and_then(|title| title.id.as_deref())),
            Self::TitleName => optional(title.map(|title| title.name.as_str())),
            Self::TitleFacet => optional(title.map(|title| title.facet.as_str())),
            Self::TitleYear => integer(title.and_then(|title| title.year).map(i64::from)),
            Self::TitlePath => optional(title.and_then(|title| title.path.as_deref())),
            Self::TitleOverview => optional(title.and_then(|title| title.overview.as_deref())),
            Self::TitlePosterUrl => optional(title.and_then(|title| title.poster_url.as_deref())),
            Self::ImdbId => optional(ids(request).and_then(|ids| ids.imdb_id.as_deref())),
            Self::TmdbId => optional(ids(request).and_then(|ids| ids.tmdb_id.as_deref())),
            Self::TvdbId => optional(ids(request).and_then(|ids| ids.tvdb_id.as_deref())),
            Self::EpisodeDisplay => optional(episode.and_then(|one| one.display.as_deref())),
            Self::EpisodeTitle => optional(episode.and_then(|one| one.title.as_deref())),
            Self::SeasonNumber => optional(episode.and_then(|one| one.season_number.as_deref())),
            Self::EpisodeNumber => optional(episode.and_then(|one| one.episode_number.as_deref())),
            Self::ReleaseTitle => optional(release.and_then(|one| one.source_title.as_deref())),
            Self::ReleaseQuality => optional(release.and_then(|one| one.quality.as_deref())),
            Self::ReleaseGroup => optional(release.and_then(|one| one.release_group.as_deref())),
            Self::ReleaseIndexer => optional(release.and_then(|one| one.indexer.as_deref())),
            Self::DownloadId => optional(download.and_then(|one| one.download_id.as_deref())),
            Self::DownloadClient => optional(download.and_then(|one| one.client_name.as_deref())),
            Self::DownloadSizeBytes => integer(download.and_then(|one| one.size_bytes)),
            Self::ImportSourcePath => optional(import.and_then(|one| one.source_path.as_deref())),
            Self::ImportDestPath => optional(import.and_then(|one| one.dest_path.as_deref())),
            Self::FilePath => optional(file_path(request)),
            Self::HealthStatus => optional(health.and_then(|one| one.status.as_deref())),
            Self::HealthMessage => optional(health.and_then(|one| one.message.as_deref())),
            Self::HealthCode => optional(health.and_then(|one| one.code.as_deref())),
            Self::QualityProfile => optional(request.quality_profile_name.as_deref()),
            Self::Payload => Value::Json(json::to_string(request)?),
        })
    }
}

fn borrowed(text: &str) -> Value<'_> {
    Value::Text(Cow::Borrowed(text))
}

fn optional(text: Option<&str>) -> Value<'_> {
    text.map_or(Value::Absent, borrowed)
}

fn integer(number: Option<i64>) -> Value<'static> {
    number.map_or(Value::Absent, Value::Integer)
}

fn ids(request: &PluginNotificationRequest) -> Option<&PluginNotificationExternalIds> {
    request.title.as_ref().map(|title| &title.external_ids)
}

/// The episode a notification is about, or the first of several.
fn episode(request: &PluginNotificationRequest) -> Option<&PluginNotificationEpisode> {
    request
        .episode
        .as_ref()
        .or_else(|| request.episodes.first())
}

fn file_path(request: &PluginNotificationRequest) -> Option<&str> {
    request
        .file
        .as_ref()
        .and_then(|file| file.primary_path.as_deref())
        .or_else(|| request.media_files.first().map(|file| file.path.as_str()))
}
