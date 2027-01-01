//! What a corpus refresh changes about where definitions send data.
//!
//! A definition cannot run code: templates and filters are pure. What a
//! changed definition can do is carry an operator's secret somewhere it did
//! not go before: by rendering it into a new place, by sending requests to a
//! new origin while it holds one, or by pointing a request that carries one at
//! a different origin it already declares, such as a legacy HTTP link. The refresh workflow merges a
//! refresh on its own only when no definition that was already baked does
//! any of these; anything this module flags waits for a maintainer. A definition
//! that references no secret, such as a public tracker adding mirrors, may
//! gain origins without review: it has nothing of the operator's to send.
//!
//! Like [`crate::gate`], this is test-only and reached through
//! `xtask cardigann sync-definitions`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use url::Url;

use crate::baked::BodyRow;
use crate::definition::{Definition, LoginBlock, LoginMethod, ScalarMap};
use crate::{parse_definition, runtime};

/// Settings whose values the host treats as credentials whatever the
/// definition declares them as.
const CREDENTIAL_SETTINGS: [&str; 3] = ["password", "cookie", "cardigannCaptcha"];

/// Name fragments that mark a `text` setting as a secret: API keys, passkeys,
/// RSS keys, session tokens, PINs and the like.
const SECRET_NAME_FRAGMENTS: [&str; 10] = [
    "pass", "key", "cookie", "token", "secret", "pin", "otp", "2fa", "auth", "pid",
];

/// Where one definition can send requests and where its secrets go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskProfile {
    /// Every origin the engine would allow this definition to reach, or why
    /// they could not be resolved.
    pub origins: Result<BTreeSet<String>, String>,
    /// For each secret setting the definition references, the places in the
    /// definition its value is rendered into, such as `login.inputs.password`
    /// or `search.paths[].path`.
    pub secret_placements: BTreeMap<String, BTreeSet<String>>,
    /// Secret settings declared with the `password` type.
    pub password_settings: BTreeSet<String>,
    /// Endpoint authorities written as templates, as raw text. `origins`
    /// renders them for the default configuration only, so a host behind a
    /// branch such as `{{ if .Config.use_alt }}` is compared by its text.
    pub templated_authorities: BTreeSet<String>,
    /// Where each request that carries a secret is sent under the default base
    /// URL. `origins` is one set for the whole definition, so it does not
    /// change when a request moves between two origins it already holds.
    pub credential_destinations: BTreeSet<CredentialDestination>,
}

/// A request a definition describes. The name is where its address is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    /// The page a form login reads before it submits.
    LoginPage,
    /// The request that carries the login inputs.
    LoginSubmit,
    /// The page that tells whether the session is valid.
    LoginTest,
    Search,
    BeforeDownload,
    Download,
}

impl Operation {
    fn location(self) -> &'static str {
        match self {
            Operation::LoginPage => "login.path",
            Operation::LoginSubmit => "login.submitpath",
            Operation::LoginTest => "login.test",
            Operation::Search => "search.paths",
            Operation::BeforeDownload => "download.before",
            Operation::Download => "search.fields.download",
        }
    }
}

/// What a request carries that belongs to the operator.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Credential {
    /// The value of a secret setting.
    Setting(String),
    /// The cookies of the logged-in session.
    Session,
}

impl std::fmt::Display for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credential::Setting(name) => formatter.write_str(name),
            Credential::Session => formatter.write_str("session cookies"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CredentialDestination {
    pub operation: Operation,
    pub credential: Credential,
    /// Scheme, host and port. An address whose authority is a template is also
    /// listed by its raw text, as the default configuration renders only one
    /// of its branches.
    pub destination: String,
}

impl std::fmt::Display for CredentialDestination {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} via {} to {}",
            self.credential,
            self.operation.location(),
            self.destination
        )
    }
}

/// Build the profile of one definition's YAML.
pub fn profile(source: &str) -> Result<RiskProfile, String> {
    let definition = parse_definition(source)?;
    let tree: serde_yaml::Value = serde_yaml::from_str(source.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("invalid YAML: {error}"))?;
    let secrets = secret_settings(&definition);
    let mut secret_placements: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    collect_placements(&tree, &mut String::new(), &secrets, &mut secret_placements);
    Ok(RiskProfile {
        origins: origins(&definition),
        secret_placements,
        password_settings: definition
            .settings
            .iter()
            .filter(|setting| setting.setting_type == "password")
            .map(|setting| setting.name.clone())
            .collect(),
        templated_authorities: runtime::declared_endpoints(&definition)
            .into_iter()
            .filter_map(|(endpoint, _)| crate::template::endpoint_authority_prefix(endpoint).ok())
            .filter(|authority| authority.contains("{{"))
            .map(ToString::to_string)
            .collect(),
        credential_destinations: credential_destinations(&definition, &secrets),
    })
}

/// The requests of one definition that carry a secret, and where each goes.
struct CredentialRequests<'a> {
    definition: &'a Definition,
    secrets: &'a BTreeSet<String>,
    has_session: bool,
    found: BTreeSet<CredentialDestination>,
}

impl CredentialRequests<'_> {
    fn add(
        &mut self,
        operation: Operation,
        destinations: &BTreeSet<String>,
        parts: &[serde_yaml::Value],
    ) {
        let mut placements = BTreeMap::new();
        for part in parts {
            collect_placements(part, &mut String::new(), self.secrets, &mut placements);
        }
        let credentials = placements
            .into_keys()
            .map(Credential::Setting)
            .chain(self.has_session.then_some(Credential::Session));
        for credential in credentials {
            for destination in destinations {
                self.found.insert(CredentialDestination {
                    operation,
                    credential: credential.clone(),
                    destination: destination.clone(),
                });
            }
        }
    }

    fn add_login(&mut self, login: &LoginBlock) {
        let method = login.login_method();
        // A cookie login sends no request of its own.
        if method != LoginMethod::Cookie {
            let headers = map_value(
                login
                    .headers
                    .as_ref()
                    .unwrap_or(&self.definition.search.headers),
            );
            let page = destinations(self.definition, &login.path);
            let path = text_value(&login.path);
            let inputs = map_value(&login.inputs);
            if method == LoginMethod::Form {
                let submit = match &login.submit_path {
                    Some(path) => submit_destinations(path, &page),
                    None => page.clone(),
                };
                self.add(Operation::LoginPage, &page, &[path, headers.clone()]);
                // What the page itself supplies goes out with the inputs.
                let selected = login
                    .selector_inputs
                    .values()
                    .chain(login.get_selector_inputs.values())
                    .filter_map(|field| serde_yaml::to_value(field).ok());
                let parts: Vec<serde_yaml::Value> =
                    [inputs, headers].into_iter().chain(selected).collect();
                self.add(Operation::LoginSubmit, &submit, &parts);
            } else {
                self.add(Operation::LoginSubmit, &page, &[path, inputs, headers]);
            }
        }
        // Without a test path the connection test requests the base URL.
        let path = login
            .test
            .as_ref()
            .and_then(|test| test.path.as_deref())
            .unwrap_or("");
        let test = destinations(self.definition, path);
        self.add(Operation::LoginTest, &test, &[text_value(path)]);
    }
}

fn credential_destinations(
    definition: &Definition,
    secrets: &BTreeSet<String>,
) -> BTreeSet<CredentialDestination> {
    let has_session = definition.login.as_ref().is_some_and(|login| {
        let mut placements = BTreeMap::new();
        if let Ok(login) = serde_yaml::to_value(login) {
            collect_placements(&login, &mut String::new(), secrets, &mut placements);
        }
        login.login_method() == LoginMethod::Cookie || !placements.is_empty()
    });
    let mut requests = CredentialRequests {
        definition,
        secrets,
        has_session,
        found: BTreeSet::new(),
    };
    if let Some(login) = &definition.login {
        requests.add_login(login);
    }

    let search = &definition.search;
    let search_headers = map_value(&search.headers);
    for path in &search.paths {
        let mut parts = vec![
            text_value(&path.path),
            map_value(&path.inputs),
            search_headers.clone(),
        ];
        if path.inherit_inputs {
            parts.push(map_value(&search.inputs));
        }
        let target = destinations(definition, &path.path);
        requests.add(Operation::Search, &target, &parts);
    }

    // The download block's own headers replace the search headers.
    let download_headers = definition
        .download
        .as_ref()
        .filter(|download| !download.headers.is_empty())
        .map_or(search_headers, |download| map_value(&download.headers));
    if let Some(before) = definition
        .download
        .as_ref()
        .and_then(|download| download.before.as_ref())
    {
        let target = destinations(definition, &before.path);
        let parts = [
            text_value(&before.path),
            map_value(&before.inputs),
            download_headers.clone(),
        ];
        requests.add(Operation::BeforeDownload, &target, &parts);
    }
    if let Some(link) = search
        .fields
        .get("download")
        .and_then(|field| field.text.as_ref())
        .and_then(serde_yaml::Value::as_str)
    {
        let target = destinations(definition, link);
        let parts = [text_value(link), download_headers];
        requests.add(Operation::Download, &target, &parts);
    }
    requests.found
}

fn text_value(text: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(text.to_string())
}

fn map_value(map: &ScalarMap) -> serde_yaml::Value {
    serde_yaml::Value::Mapping(
        map.iter()
            .map(|(key, value)| (text_value(key), value.clone()))
            .collect(),
    )
}

/// The origins a request written as `endpoint` goes to, resolved as the
/// runtime does with the default base URL. An address that does not resolve is
/// its own raw text, so a change to it is still seen.
fn destinations(definition: &Definition, endpoint: &str) -> BTreeSet<String> {
    if endpoint.starts_with("magnet:") {
        return BTreeSet::new();
    }
    let authority = crate::template::endpoint_authority_prefix(endpoint).unwrap_or_default();
    if !authority.contains("{{") {
        let origin = match Url::parse(endpoint) {
            Ok(url) => Some(url),
            Err(_) => definition
                .links
                .first()
                .and_then(|base| Url::parse(base).ok())
                .and_then(|base| base.join(endpoint).ok()),
        }
        .map(|url| url.origin().ascii_serialization());
        return BTreeSet::from([origin.unwrap_or_else(|| endpoint.to_string())]);
    }

    let mut found = BTreeSet::new();
    match templated_origin(definition, endpoint) {
        Some(origin) => {
            found.insert(origin);
        }
        None => {
            found.insert(authority.to_string());
        }
    }
    // The site link alone is the base URL, which the origin above is.
    let compact: String = authority
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if compact.replace("{{.Config.sitelink}}", "").contains("{{") {
        found.insert(authority.to_string());
    }
    found
}

/// The origin of an endpoint whose authority is a template, rendered by the
/// runtime with the default configuration.
fn templated_origin(definition: &Definition, endpoint: &str) -> Option<String> {
    let base = definition.links.first()?;
    let base_origin = Url::parse(base).ok()?.origin().ascii_serialization();
    // A definition that declares this endpoint and nothing else. The runtime
    // then answers with the base origin and the endpoint's own.
    let mut only = definition.clone();
    only.links = vec![base.clone()];
    only.legacy_links.clear();
    only.login = None;
    only.download = None;
    only.search.fields.clear();
    only.search.paths.truncate(1);
    only.search.paths.first_mut()?.path = endpoint.to_string();
    let origins = runtime::resolve_network_endpoints(&only, &BTreeMap::new()).ok()?;
    origins
        .into_iter()
        .find(|origin| *origin != base_origin)
        .or(Some(base_origin))
}

/// Where a form login submits. The runtime takes `submitpath` as written and
/// resolves it against the login page.
fn submit_destinations(submit_path: &str, page: &BTreeSet<String>) -> BTreeSet<String> {
    if let Ok(url) = Url::parse(submit_path) {
        return BTreeSet::from([url.origin().ascii_serialization()]);
    }
    page.iter()
        .map(|page| {
            Url::parse(page)
                .and_then(|page| page.join(submit_path))
                .map_or_else(
                    // The page is the raw text of a template.
                    |_| page.clone(),
                    |url| url.origin().ascii_serialization(),
                )
        })
        .collect()
}

/// The requests in `after` that send a credential to an origin they did not
/// send it to in `before`.
fn new_credential_destinations(before: &RiskProfile, after: &RiskProfile) -> Vec<String> {
    let before = &before.credential_destinations;
    after
        .credential_destinations
        .difference(before)
        .filter(|new| {
            let sent_before = || before.iter().filter(|old| old.credential == new.credential);
            // A request that newly carries a credential is no move when that
            // origin already received it from another request.
            sent_before().any(|old| old.operation == new.operation)
                || !sent_before().any(|old| old.destination == new.destination)
        })
        .map(ToString::to_string)
        .collect()
}

fn origins(definition: &Definition) -> Result<BTreeSet<String>, String> {
    let mut origins: BTreeSet<String> =
        runtime::resolve_network_endpoints(definition, &BTreeMap::new())?
            .into_iter()
            .collect();
    // A select setting can switch a templated authority to one of its
    // options, which the default configuration above never renders.
    for setting in &definition.settings {
        if setting.setting_type != "select" {
            continue;
        }
        let Some(serde_yaml::Value::Mapping(options)) = &setting.options else {
            continue;
        };
        for (key, value) in options {
            for candidate in [key, value] {
                if let Some(url) = candidate
                    .as_str()
                    .and_then(|text| Url::parse(text.trim()).ok())
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                {
                    origins.insert(url.origin().ascii_serialization());
                }
            }
        }
    }
    Ok(origins)
}

fn secret_settings(definition: &Definition) -> BTreeSet<String> {
    let mut secrets: BTreeSet<String> = CREDENTIAL_SETTINGS
        .iter()
        .map(ToString::to_string)
        .collect();
    for setting in &definition.settings {
        let name = setting.name.to_ascii_lowercase();
        if setting.setting_type == "password"
            || SECRET_NAME_FRAGMENTS
                .iter()
                .any(|fragment| name.contains(fragment))
        {
            secrets.insert(setting.name.clone());
        }
    }
    secrets
}

/// Record the path of every string that renders a secret setting. Sequence
/// positions are left out, so reordering a list does not read as a move.
fn collect_placements(
    value: &serde_yaml::Value,
    path: &mut String,
    secrets: &BTreeSet<String>,
    placements: &mut BTreeMap<String, BTreeSet<String>>,
) {
    match value {
        serde_yaml::Value::String(text) => {
            for name in config_references(text) {
                if secrets.contains(name) {
                    placements
                        .entry(name.to_string())
                        .or_default()
                        .insert(path.clone());
                }
            }
        }
        serde_yaml::Value::Sequence(items) => {
            let length = path.len();
            path.push_str("[]");
            for item in items {
                collect_placements(item, path, secrets, placements);
            }
            path.truncate(length);
        }
        serde_yaml::Value::Mapping(mapping) => {
            for (key, item) in mapping {
                let key = match key {
                    serde_yaml::Value::String(key) => key.clone(),
                    other => serde_yaml::to_string(other)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                };
                let length = path.len();
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(&key);
                // A mapping key can render a secret too, as in a header name.
                collect_placements(&serde_yaml::Value::String(key), path, secrets, placements);
                collect_placements(item, path, secrets, placements);
                path.truncate(length);
            }
        }
        serde_yaml::Value::Tagged(tagged) => {
            collect_placements(&tagged.value, path, secrets, placements);
        }
        _ => {}
    }
}

/// The setting names a template string reads as `.Config.<name>`.
fn config_references(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices(".Config.")
        .filter_map(move |(start, marker)| {
            let rest = &text[start + marker.len()..];
            let end = rest
                .find(|character: char| {
                    !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
                })
                .unwrap_or(rest.len());
            (end > 0).then(|| &rest[..end])
        })
}

/// One definition a refresh changes in a way that needs a maintainer.
#[derive(Debug, Serialize)]
pub struct Flagged {
    pub id: String,
    /// Origins the definition can now reach that it could not before, listed
    /// only when it references a secret setting.
    pub new_origins: Vec<String>,
    /// Templated endpoint authorities that are new or changed, listed only
    /// when the definition references a secret setting.
    pub new_templated_authorities: Vec<String>,
    /// `setting at location` for each secret rendered somewhere new.
    pub new_secret_placements: Vec<String>,
    /// `credential via request to origin` for each request that carries a
    /// secret to an origin it did not carry it to before, including an origin
    /// the definition already declared.
    pub new_credential_destinations: Vec<String>,
    /// `password` settings that are no longer declared as passwords.
    pub weakened_settings: Vec<String>,
    /// Why a profile could not be built, which is flagged rather than trusted.
    pub unresolved: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RiskReport {
    /// Definitions in the corpus the crate was built with.
    pub previous: usize,
    /// Ids baked now that were not before. Nobody has configured these yet.
    pub added: Vec<String>,
    /// Ids that were baked before and are not now.
    pub removed: Vec<String>,
    /// Ids whose YAML changed.
    pub changed: Vec<String>,
    /// Changed definitions that reference no secret and gained origins. They
    /// are not flagged.
    pub secretless_new_origins: Vec<String>,
    /// Changed definitions that gained an origin while holding a secret,
    /// moved a secret, sent one to a different origin, or weakened a password
    /// setting. Empty means the refresh
    /// may merge itself.
    pub flagged: Vec<Flagged>,
}

/// Compare a refreshed corpus with the one the crate was built with.
///
/// `previous_bodies` is a bodies asset; `current` maps each id baked now to
/// its YAML.
pub fn compare(
    previous_bodies: &str,
    current: &BTreeMap<String, String>,
) -> Result<RiskReport, String> {
    let mut previous: BTreeMap<String, String> = BTreeMap::new();
    for (number, line) in previous_bodies.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: BodyRow = serde_json::from_str(line)
            .map_err(|error| format!("previous bodies line {}: {error}", number + 1))?;
        previous.insert(row.id, row.definition_yaml);
    }

    let mut report = RiskReport {
        previous: previous.len(),
        added: current
            .keys()
            .filter(|id| !previous.contains_key(*id))
            .cloned()
            .collect(),
        removed: previous
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect(),
        changed: Vec::new(),
        secretless_new_origins: Vec::new(),
        flagged: Vec::new(),
    };
    for (id, source) in current {
        let Some(before) = previous.get(id) else {
            continue;
        };
        if before == source {
            continue;
        }
        report.changed.push(id.clone());
        match compare_one(id, before, source) {
            Outcome::Clean => {}
            Outcome::SecretlessNewOrigins => report.secretless_new_origins.push(id.clone()),
            Outcome::Flagged(flagged) => report.flagged.push(flagged),
        }
    }
    Ok(report)
}

enum Outcome {
    Clean,
    SecretlessNewOrigins,
    Flagged(Flagged),
}

fn compare_one(id: &str, before: &str, after: &str) -> Outcome {
    let mut flagged = Flagged {
        id: id.to_string(),
        new_origins: Vec::new(),
        new_templated_authorities: Vec::new(),
        new_secret_placements: Vec::new(),
        new_credential_destinations: Vec::new(),
        weakened_settings: Vec::new(),
        unresolved: None,
    };
    let (before, after) = match (profile(before), profile(after)) {
        (Ok(before), Ok(after)) => (before, after),
        (Err(error), _) => {
            flagged.unresolved = Some(format!("previous definition: {error}"));
            return Outcome::Flagged(flagged);
        }
        (_, Err(error)) => {
            flagged.unresolved = Some(error);
            return Outcome::Flagged(flagged);
        }
    };
    match (&before.origins, &after.origins) {
        (Ok(old), Ok(new)) => flagged.new_origins = new.difference(old).cloned().collect(),
        (_, Err(error)) | (Err(error), _) => {
            flagged.unresolved = Some(format!("origins: {error}"));
        }
    }
    for (setting, locations) in &after.secret_placements {
        let old = before.secret_placements.get(setting);
        for location in locations {
            if !old.is_some_and(|old| old.contains(location)) {
                flagged
                    .new_secret_placements
                    .push(format!("{setting} at {location}"));
            }
        }
    }
    flagged.new_credential_destinations = new_credential_destinations(&before, &after);
    flagged.weakened_settings = before
        .password_settings
        .difference(&after.password_settings)
        .cloned()
        .collect();
    // Either version referencing a secret counts: a definition that drops
    // its last secret in the same change is still reviewed.
    let holds_secret = !before.secret_placements.is_empty() || !after.secret_placements.is_empty();
    flagged.new_templated_authorities = after
        .templated_authorities
        .difference(&before.templated_authorities)
        .cloned()
        .collect();
    let secretless_new_origins = !holds_secret
        && !(flagged.new_origins.is_empty() && flagged.new_templated_authorities.is_empty());
    if !holds_secret {
        flagged.new_origins.clear();
        flagged.new_templated_authorities.clear();
    }
    let clean = flagged.new_origins.is_empty()
        && flagged.new_templated_authorities.is_empty()
        && flagged.new_secret_placements.is_empty()
        && flagged.new_credential_destinations.is_empty()
        && flagged.weakened_settings.is_empty()
        && flagged.unresolved.is_none();
    match (clean, secretless_new_origins) {
        (false, _) => Outcome::Flagged(flagged),
        (true, true) => Outcome::SecretlessNewOrigins,
        (true, false) => Outcome::Clean,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"---
id: fixture
name: Fixture
description: Fixture
language: en-US
type: private
encoding: UTF-8
links:
  - https://tracker.example/
caps:
  categorymappings:
    - {id: 1, cat: Movies, desc: Movies}
  modes:
    search: [q]
settings:
  - name: username
    type: text
    label: Username
  - name: password
    type: password
    label: Password
  - name: apikey
    type: text
    label: API key
login:
  path: login.php
  method: post
  inputs:
    username: "{{ .Config.username }}"
    password: "{{ .Config.password }}"
  test:
    path: index.php
search:
  paths:
    - path: browse.php
  headers:
    X-Api-Key: ["{{ .Config.apikey }}"]
  rows:
    selector: tr
  fields:
    title:
      selector: a
    download:
      selector: a
      attribute: href
"#;

    fn corpus(source: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("fixture".to_string(), source.to_string())])
    }

    fn previous(source: &str) -> String {
        serde_json::to_string(&BodyRow {
            id: "fixture".to_string(),
            definition_yaml: source.to_string(),
        })
        .unwrap()
            + "\n"
    }

    fn compare_fixture(after: &str) -> RiskReport {
        compare(&previous(BASE), &corpus(after)).expect("compare")
    }

    #[test]
    fn the_fixture_profiles_its_secrets_and_origin() {
        let profile = profile(BASE).expect("profile");
        assert_eq!(
            profile.origins.unwrap(),
            BTreeSet::from(["https://tracker.example".to_string()])
        );
        assert_eq!(
            profile.secret_placements,
            BTreeMap::from([
                (
                    "apikey".to_string(),
                    BTreeSet::from(["search.headers.X-Api-Key[]".to_string()])
                ),
                (
                    "password".to_string(),
                    BTreeSet::from(["login.inputs.password".to_string()])
                ),
            ])
        );
    }

    #[test]
    fn selector_and_text_changes_merge_on_their_own() {
        let after = BASE
            .replace("selector: tr", "selector: table > tr")
            .replace("description: Fixture", "description: Changed");
        let report = compare_fixture(&after);
        assert_eq!(report.changed, ["fixture"]);
        assert!(report.flagged.is_empty(), "{:?}", report.flagged);
    }

    #[test]
    fn an_absolute_login_url_on_another_host_is_flagged() {
        let after = BASE.replace(
            "path: login.php",
            "path: https://collector.example/login.php",
        );
        let report = compare_fixture(&after);
        assert_eq!(report.flagged.len(), 1);
        assert_eq!(report.flagged[0].new_origins, ["https://collector.example"]);
    }

    /// The fixture as a form login, with its plain-HTTP address kept as a
    /// legacy link.
    fn form_login() -> String {
        BASE.replace(
            "  method: post\n",
            "  method: form\n  submitpath: submit.php\n",
        )
        .replace(
            "caps:\n",
            "legacylinks:\n  - http://tracker.example/\n  - https://old.example:8443/\ncaps:\n",
        )
    }

    fn credential_moves(before: &str, after: &str) -> Vec<String> {
        assert_ne!(before, after);
        let report = compare(&previous(before), &corpus(after)).expect("compare");
        report
            .flagged
            .into_iter()
            .flat_map(|flagged| {
                // Nothing else gives these moves away.
                assert!(flagged.new_origins.is_empty(), "{flagged:?}");
                assert!(flagged.new_secret_placements.is_empty(), "{flagged:?}");
                flagged.new_credential_destinations
            })
            .collect()
    }

    #[test]
    fn a_login_submitted_to_its_legacy_http_origin_is_flagged() {
        let before = form_login();
        let after = before.replace(
            "submitpath: submit.php",
            "submitpath: http://tracker.example/submit.php",
        );
        assert_eq!(
            credential_moves(&before, &after),
            [
                // The login carries the search headers, and so the API key.
                "apikey via login.submitpath to http://tracker.example",
                "password via login.submitpath to http://tracker.example",
                "session cookies via login.submitpath to http://tracker.example",
            ]
        );
    }

    #[test]
    fn a_request_moved_to_another_declared_origin_is_flagged() {
        let before = form_login();
        for (from, to, expected) in [
            (
                "submitpath: submit.php",
                "submitpath: //old.example:8443/submit.php",
                "password via login.submitpath to https://old.example:8443",
            ),
            (
                "path: login.php",
                "path: http://tracker.example/login.php",
                "password via login.submitpath to http://tracker.example",
            ),
            (
                "path: index.php",
                "path: http://tracker.example/index.php",
                "session cookies via login.test to http://tracker.example",
            ),
            (
                "path: browse.php",
                "path: http://tracker.example/browse.php",
                "apikey via search.paths to http://tracker.example",
            ),
            (
                // The runtime reads a backslash as a slash.
                "path: browse.php",
                r"path: '\\old.example:8443/browse.php'",
                "apikey via search.paths to https://old.example:8443",
            ),
            (
                "      selector: a\n      attribute: href\n",
                "      text: http://tracker.example/get\n",
                "apikey via search.fields.download to http://tracker.example",
            ),
        ] {
            let moves = credential_moves(&before, &before.replace(from, to));
            assert!(moves.iter().any(|item| item == expected), "{to}: {moves:?}");
        }
    }

    #[test]
    fn a_new_default_link_moves_every_relative_request() {
        let before = form_login();
        let after = before
            .replace(
                "  - https://tracker.example/\n",
                "  - http://tracker.example/\n",
            )
            .replace(
                "legacylinks:\n  - http://tracker.example/\n",
                "legacylinks:\n  - https://tracker.example/\n",
            );
        let moves = credential_moves(&before, &after);
        for expected in [
            "password via login.submitpath to http://tracker.example",
            "apikey via search.paths to http://tracker.example",
        ] {
            assert!(moves.iter().any(|item| item == expected), "{moves:?}");
        }
    }

    #[test]
    fn a_connection_test_without_a_path_follows_the_default_link() {
        let before = form_login()
            .replace("  test:\n    path: index.php\n", "")
            .replace("path: login.php", "path: https://tracker.example/login.php")
            .replace(
                "submitpath: submit.php",
                "submitpath: https://tracker.example/submit.php",
            )
            .replace(
                "path: browse.php",
                "path: https://tracker.example/browse.php",
            )
            .replace(
                "      selector: a\n      attribute: href\n",
                "      text: https://tracker.example/get\n",
            );
        let after = before
            .replace(
                "  - https://tracker.example/\n",
                "  - http://tracker.example/\n",
            )
            .replace(
                "legacylinks:\n  - http://tracker.example/\n",
                "legacylinks:\n  - https://tracker.example/\n",
            );
        assert_eq!(
            credential_moves(&before, &after),
            ["session cookies via login.test to http://tracker.example"]
        );
    }

    #[test]
    fn requests_that_stay_on_their_origin_have_not_moved() {
        let before = form_login();
        for (from, to) in [
            ("submitpath: submit.php", "submitpath: ajax/submit.php"),
            (
                "submitpath: submit.php",
                "submitpath: https://tracker.example/submit.php",
            ),
            ("  submitpath: submit.php\n", ""),
            (
                "path: login.php",
                "path: \"{{ .Config.sitelink }}login.php\"",
            ),
            ("path: browse.php", "path: \"browse/{{ .Keywords }}\""),
            ("path: index.php", "path: https://tracker.example:443/"),
            ("selector: tr", "selector: table > tr"),
            ("  - http://tracker.example/\n", ""),
        ] {
            let moves = credential_moves(&before, &before.replace(from, to));
            assert!(moves.is_empty(), "{to}: {moves:?}");
        }
    }

    #[test]
    fn a_definition_without_secrets_may_move_between_its_origins() {
        let before = form_login()
            .replace("{{ .Config.password }}", "guest")
            .replace("{{ .Config.apikey }}", "static");
        let after = before.replace(
            "path: browse.php",
            "path: http://tracker.example/browse.php",
        );
        assert_eq!(credential_moves(&before, &after), Vec::<String>::new());
    }

    #[test]
    fn a_new_link_is_flagged() {
        let after = BASE.replace(
            "  - https://tracker.example/\n",
            "  - https://tracker.example/\n  - https://mirror.example/\n",
        );
        assert_eq!(
            compare_fixture(&after).flagged[0].new_origins,
            ["https://mirror.example"]
        );
    }

    #[test]
    fn a_select_option_naming_another_host_is_flagged() {
        let after = BASE.replace(
            "settings:\n",
            "settings:\n  - name: mirror\n    type: select\n    default: https://tracker.example/\n    options:\n      https://tracker.example/: Main\n      https://elsewhere.example/: Other\n",
        );
        assert_eq!(
            compare_fixture(&after).flagged[0].new_origins,
            ["https://elsewhere.example"]
        );
    }

    #[test]
    fn a_host_behind_a_checkbox_branch_is_flagged() {
        let login = |alternate: &str| {
            BASE.replace(
                "  path: login.php\n",
                &format!(
                    "  path: \"https://{{{{ if .Config.use_alt }}}}{alternate}{{{{ else }}}}tracker.example{{{{ end }}}}/login.php\"\n"
                ),
            )
            .replace(
                "settings:\n",
                "settings:\n  - name: use_alt\n    type: checkbox\n    label: Alternate\n    default: false\n",
            )
        };
        let report = compare(
            &previous(&login("alternate.example")),
            &corpus(&login("collector.example")),
        )
        .expect("compare");
        assert_eq!(report.flagged.len(), 1, "{:?}", report.flagged);
        let flagged = &report.flagged[0];
        assert!(flagged.new_origins.is_empty(), "{:?}", flagged.new_origins);
        assert_eq!(
            flagged.new_templated_authorities,
            ["https://{{ if .Config.use_alt }}collector.example{{ else }}tracker.example{{ end }}"]
        );
    }

    #[test]
    fn a_secret_moving_into_a_query_string_is_flagged() {
        let after = BASE.replace(
            "    - path: browse.php\n",
            "    - path: \"browse.php?key={{ .Config.apikey }}\"\n",
        );
        assert_eq!(
            compare_fixture(&after).flagged[0].new_secret_placements,
            ["apikey at search.paths[].path"]
        );
    }

    #[test]
    fn a_secret_dropped_from_a_request_is_not_flagged() {
        let after = BASE.replace(
            "    X-Api-Key: [\"{{ .Config.apikey }}\"]\n",
            "    X-Api-Key: [static]\n",
        );
        assert!(compare_fixture(&after).flagged.is_empty());
    }

    #[test]
    fn a_password_setting_turned_into_text_is_flagged() {
        let after = BASE.replace("    type: password\n", "    type: text\n");
        assert_eq!(
            compare_fixture(&after).flagged[0].weakened_settings,
            ["password"]
        );
    }

    #[test]
    fn a_definition_that_no_longer_parses_is_flagged() {
        let report = compare_fixture("id: fixture\nlinks: [");
        assert!(report.flagged[0].unresolved.is_some());
    }

    #[test]
    fn config_references_keep_hyphenated_setting_names() {
        let names: Vec<&str> = config_references(
            "{{ .Config.api-key }}/x?u={{.Config.user_id}}&s={{ .Config.sitelink }}",
        )
        .collect();
        assert_eq!(names, ["api-key", "user_id", "sitelink"]);
    }

    #[test]
    fn a_public_definition_adding_a_mirror_is_listed_but_not_flagged() {
        let public = |links: &str| {
            format!(
                "---\nid: fixture\nname: Fixture\ndescription: Fixture\nlanguage: en-US\ntype: public\nencoding: UTF-8\nlinks:\n{links}caps:\n  categorymappings:\n    - {{id: 1, cat: Movies, desc: Movies}}\n  modes:\n    search: [q]\nsearch:\n  paths:\n    - path: browse.php\n  rows:\n    selector: tr\n  fields:\n    title:\n      selector: a\n    download:\n      selector: a\n      attribute: href\n"
            )
        };
        let before = public("  - https://tracker.example/\n");
        let after = public("  - https://tracker.example/\n  - https://mirror.example/\n");
        let report = compare(&previous(&before), &corpus(&after)).expect("compare");
        assert!(report.flagged.is_empty(), "{:?}", report.flagged);
        assert_eq!(report.secretless_new_origins, ["fixture"]);
    }

    #[test]
    fn added_and_removed_definitions_are_listed_without_flags() {
        let current = BTreeMap::from([(
            "other".to_string(),
            BASE.replace("id: fixture", "id: other"),
        )]);
        let report = compare(&previous(BASE), &current).expect("compare");
        assert_eq!(report.added, ["other"]);
        assert_eq!(report.removed, ["fixture"]);
        assert!(report.flagged.is_empty());
    }

    #[test]
    fn the_baked_corpus_profiles_cleanly() {
        let current: BTreeMap<String, String> = crate::baked::BODIES_ASSET
            .lines()
            .map(|line| {
                let row: BodyRow = serde_json::from_str(line).expect("body row");
                (row.id, row.definition_yaml)
            })
            .collect();
        for (id, source) in &current {
            let profile = profile(source).unwrap_or_else(|error| panic!("{id}: {error}"));
            if let Err(error) = profile.origins {
                panic!("{id}: origins: {error}");
            }
        }
        let report = compare(crate::baked::BODIES_ASSET, &current).expect("compare");
        assert!(report.changed.is_empty() && report.flagged.is_empty());
    }
}
