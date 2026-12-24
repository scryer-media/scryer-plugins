# SeaDex scoring pack

The full-snapshot pack adds **14.6 MiB RSS in the fresh-load runtime test** and
**18.1 MiB** when validation and loading run in the same process. Both are below
the 25 MiB target. These are local measurements, not a process-wide memory
guarantee; concurrent searches add evaluator state. The pack uses pure Rego with
no SeaDex-specific host functions.

This directory builds a schema-v1 community rule pack from a SeaDex snapshot.
It uses only the Go standard library. The generated pack has one installed
anime ruleset with fourteen mutually exclusive scoring branches: info hash,
torrent ID, torrent size, strict, tolerant, batch and tracker listing, each best
or listed.

## Build commands

Run commands from this directory:

```sh
go run . fetch --output snapshot.json.gz
go run . generate --snapshot snapshot.json.gz --output-dir .. --pack-version 1.0.81
go run . check --snapshot snapshot.json.gz --output-dir .. --pack-version 1.0.81
```

`fetch` retrieves every SeaDex page and writes a normalized snapshot. It
rejects incomplete pagination or malformed required fields before replacing an
existing output. The output path may end in `.json` or `.json.gz`.

`generate` works entirely offline when given a saved normalized snapshot. It
writes these deterministic artifacts:

- `seadex-scoring.json` — installable community pack.
- `seadex-scoring.rego` — readable generated policy.
- `seadex-coverage.json` — snapshot checksum, converter revision, source
  additions/removals, matching coverage, skipped records, ambiguities, and
  stale overrides.

Use `--previous-snapshot /path/to/previous.json.gz` with `generate` or
`check` to include added and removed SeaDex entry and release IDs in coverage.
Use `--overrides /path/to/overrides.json` to apply reviewed aliases or
exclusions. No overrides file is committed; the default is an empty override
set. `check` regenerates in memory and exits nonzero when any artifact is
missing or differs; it does not write artifacts.

`refresh` stages the next stable patch version from an already-fetched snapshot:

```sh
go run . refresh \
  --snapshot /tmp/seadex-incoming.json.gz \
  --previous-snapshot snapshot.json.gz \
  --current-pack ../seadex-scoring.json \
  --output-dir /tmp/seadex-staged
```

The output directory must not exist. When the generated scoring policy changes,
it receives all three artifacts and `snapshot.json.gz`, with additions and
removals measured against the previous snapshot. Identical policy output,
including changes only to notes or timestamps, produces no files and keeps the
current version. The command prints JSON containing `changed`, `version`, and
the fetched `snapshot_sha256`; `--github-output "$GITHUB_OUTPUT"` also appends
these three workflow outputs. On an unchanged result, the checksum describes
the fetched snapshot, while the committed snapshot remains untouched.

This command performs no network requests, source-checkout edits, commits, or
publication. It rejects empty snapshots, malformed inputs, stale overrides,
prerelease versions, and existing staging destinations before replacing any
valid output. Pass the same `--overrides` file used by the current pack.

The scheduled `seadex-daily-refresh` workflow runs `fetch` and `refresh`, copies
a staged result into place, reruns `check` with the previous snapshot, validates
the generated policy on the pinned Scryer runtime, and opens a signed
generated-only pull request that publishes after it merges. See the
[refresh helper README](../refresh/README.md) for the shared activation steps.

`--pack-version` sets the immutable SemVer version written to both the pack
and coverage report. It defaults to `1.0.0`. The pack is non-customizable
(`customizable: false`). Supply the
same explicit version to `generate` and `check`; a different version makes
`check` report the existing artifacts as outdated.

For a snapshot refresh, review the coverage changes against
`--previous-snapshot` and any reviewed overrides, choose the next pack
version, then regenerate and check with that exact `--pack-version`. The
converter never fetches automatically or publishes a pack. Publication after
merge remains a separately authorized operator action.

## Snapshot and overrides

The normalized snapshot preserves SeaDex entry IDs, AniList IDs, timestamps,
notes, theoretical-best text, release IDs, release groups, best flags, torrent
info hashes, tracker names and links where SeaDex publishes them, and file names
and sizes, including excluded files. A hash SeaDex withholds is left out. It
also preserves release tags such as `Broken` or `Incomplete`, the dual audio
flag, the grouped link, the entry's incomplete flag and its comparison links.
These, the notes and the theoretical-best text are retained for review only;
they are never converted into scoring rules. Snapshots written before a field
was kept stay valid.

Overrides are intentionally narrow and keyed by a SeaDex release ID:

```json
{
  "schema_version": 1,
  "releases": {
    "seadex-release-id": {
      "exclude": false,
      "aliases": ["Reviewed complete-season name"]
    }
  }
}
```

`exclude: true` removes that release from matching. An alias is explicit
release-name evidence, including a reviewed batch alias; it does not turn
other releases by the same group into recommendations. The coverage report
lists override keys whose release IDs no longer exist upstream.

## Matching and scoring

The rule applies only to the `anime` facet and requires `input.context.is_anime`.
Only the torrent size match inspects protocol. From `input.release.extra` it reads only
`info_hash`, and only on a host whose rule input has no `info_hash` field.

Info hash matching runs first. When the candidate's `info_hash` is one that
SeaDex lists, that listing's level decides, whatever the title says. A hash
SeaDex does not list falls through to the next match.

Torrent ID matching runs next. A tracker's torrent page carries a number that
names one torrent, and SeaDex links to that page. The pack keeps the number of
every AnimeBytes and Nyaa link. When the candidate's `tracker` and
`tracker_torrent_id` name such a torrent, that listing's level decides,
whatever the title says. This is the only exact match for AnimeBytes, whose
hashes SeaDex withholds. A number counts only on its own tracker. A host
without these two fields skips this match.

Torrent size matching runs only for a torrent candidate with neither an info
hash nor a torrent ID. It covers releases whose info hash SeaDex withholds, on a
host that does not report the torrent ID. The candidate's size must equal the
sum of the release's file sizes to the byte, and its title must name the same
release group. The group counts when it stands at the start or end of the title
or in a property such as `Softsubs (Group)`. An indexer that rounds sizes gives
no match, and neither does a title without the group. A host that does not pass
the protocol to rules skips this match.

Strict matching compares lower-cased video basenames after path removal,
recognized video-extension removal, and basic whitespace normalization. It
retains episode, season, version, source, resolution, codec, and checksum
tokens.

Source names and aliases containing `İ` or `Σ` are conservatively excluded
because Go and the runtime can lowercase those characters differently. The
coverage reason is `unsupported_unicode_case_mapping`; no records in the
included snapshot require this exclusion. Other non-Latin strict names remain
eligible.

The policy stores repeated literal filename text once, with exact correlated
tuples for numeric tokens and CRCs. Constant captures are checked explicitly;
season, episode, version, resolution, codec and checksum values cannot be
recombined across records. Names that share no template but share a start and an
end, such as episodes with their own titles, store the start and the end once
and each name's complete text between them as one record, so an episode number
matches only with its own title. This form is used only where it is smaller.
Other names remain complete framed strings. All name indexes select buckets by
Unicode-scalar length, then compare exact evidence within that bucket. This is reversible encoding, not a
hash or a broadened filename pattern. One cached match result supplies all
score branches for each candidate.

Tolerant matching runs only after a strict miss. It normalizes separators and
brackets, removes a standalone bracketed CRC, and requires a nonempty declared
release group that visibly occurs at the beginning or end of the raw title.
The source filename must carry the same edge group. Tolerant matching skips
non-ASCII evidence to avoid collapsing non-Latin titles. It never treats every
release from a recommended group as recommended.

Batch matching runs after the name matches, and only for a candidate with
neither an info hash nor a torrent ID. A candidate has no info hash when the
host reports none, or, on a host that predates the field, when its indexer
announced no usable hash. A release supports a batch match when its
episodes share one name template that differs only in episode number, episode
title and CRC, form one complete run, and carry a resolution, source or codec
token:

- Creditless openings and endings, menus, previews, PVs, commercials and
  specials (`S00E01`, `SP01`) that come with a season are set aside first. They
  still count as evidence that another release's key is shared.
- An episode title ends at the first bracket or the first resolution, source or
  codec token. Everything after it must be equal in every file, and either every
  file has a title or none has. A word that every title repeats joins the other
  tokens. A version, `REPACK` or `PROPER` on some of the files refuses the
  release.
- A number without a dash before it (`Show 05 [1080p]`) is an episode only when
  every file has the same title before it and the run starts at episode 0 or 1.

The candidate must then show the same edge group, the same title, exactly the
same set of other tokens, and either that season alone (`S01`, `Season 1`) or,
for files without a season, that exact episode range (`01-12`). `Batch` and `Complete` are ignored.
The whole title is compared, so `In/Spectre` equals `InSpectre`. A key
receives no bonus when releases with different episode files share it, when a
release without one file template shares it, or when a strict key equals it.
Coverage reports these cases.

Tracker listing matching runs last, also only for a candidate with neither an
info hash nor a torrent ID. It covers AnimeBytes, whose hashes SeaDex withholds and whose titles the
indexer builds from tracker properties, such as
`[Group] Show S01 [Blu-ray][MKV][h265 10-bit][1080p][FLAC 2.0][Softsubs (Group)]`.
A title qualifies only in that form: the same group in front and in a
`Softsubs`, `Hardsubs`, `RAW` or `Translated` property, one season, then nothing
but bracketed properties. Each release SeaDex lists on AnimeBytes gives at most
one key, taken from the file name template described above:

- Group, show and season must be equal. A season at the end of the show's name
  (`Show 2nd Season`) counts as the season and must agree with the `S` number.
  Files without a season count as season 1 when their run starts at episode 1
  or earlier.
- Source class, resolution and video codec are compared by meaning, so `BD`
  equals `Blu-ray` and `HEVC` equals `h265`. The files must state a source or a
  resolution, and the title must state every one of these facts the files
  state. `Remux` must be stated by both or by neither. A side that states two
  values for one fact, or names a disc image, does not match.
- Container, bit depth, audio and subtitle properties are ignored. A tracker
  lists one audio format where files can name several or none.

A key receives no bonus when any other release by that group for the same show
and season, on any tracker, has different files and does not contradict the
key's facts. Prowlarr can label any season `S01`, so a season 1 key is also
refused when such a release exists for another season. An alias at a different
level refuses the key too. Coverage reports refused keys as
`tracker_listing` ambiguities and releases without a usable season or facts as
skipped. A snapshot without tracker names produces no tracker listing keys.

A host whose rule input has no `info_hash` field passes the indexer's own
value as `input.release.extra.info_hash`. The policy lower-cases it, drops a
`urn:btih:` prefix and uses it when 40 hex digits remain; any other value is
ignored. Without such a value, the release counts as having no hash. The policy reads
these fields and the torrent ID fields through `input.release`, because such a host rejects a direct
reference to a field it does not know.

Samples, extras, trailers, non-video files and generic numeric-only names are
excluded. Duplicate recommendations can collapse only when raw group spelling,
signature, and file size agree. The AniList entry does not matter: one release
listed under several entries is one recommendation, and coverage still lists
every entry. A recommendation SeaDex lists at both levels receives the lower
one, `+200`, in every kind of match, and coverage reports its keys under
`matching.lower_level`. Conflicts, CRC-only variants, different sizes, and
normalized group ambiguities receive no bonus and are reported. A strict
collision also prevents tolerant fallback.

An accepted release yields exactly one entry:

- `+400` for a SeaDex best release.
- `+200` for another listed release.

The score codes name the kind of match and its level. Existing
quality-profile restrictions remain in effect.

The rendered source has one ruleset and fourteen scoring branches, plus shared
normalization, decoding and collision helpers. The helper count exceeds the
original 10–15 estimate; it does not create rules per anime or per release.

## Snapshot and generated coverage

The fetched snapshot contains 3,046 entries, 9,476 unique release IDs, 9,963
release occurrences, and 148,474 file occurrences. The compressed snapshot is
2,670,170 bytes.

The figures below describe one generated policy and coverage report. The current
values are in the `matching` section of `seadex-coverage.json`.

The generated policy retains 66,414 strict and 54,889 tolerant accepted keys,
5,121 info hashes, 9,465 torrent IDs, 4,353 torrent sizes, 2,055 batch keys and
1,626 tracker listing keys. The torrent IDs cover every AnimeBytes and Nyaa release in the snapshot.
The names take 4,125 direct records in 245 buckets (maximum 64 records), 18,403
names in 1,957 shared frames, and 7,233 templates in 264 buckets (maximum 122
skeletons). Strict collision blockers are included in these physical counts;
tolerant conflicts remain excluded from accepted lookups. The full Rego source
is 2,686,171 bytes and 62,258 logical lines.

Coverage reports 9,925 included entry/release pairs, 40,081 file or branch
skip records, and 1,214 ambiguous signature keys. These counts are not
disjoint: one source record can contribute to more than one category.

## Tests and engine validation

Run the Go unit tests with:

```sh
go test ./...
```

The offline engine harness copies only Scryer's rule crate and its existing
dependency declarations into temporary storage, then uses its package rewrite,
validation, build, and evaluation path:

```sh
go run ./validation \
  --scryer /path/to/scryer \
  --jobs /path/to/jobs.json \
  --report /path/to/report.json \
  --max-added-rss-mib 25
```

This default installation-phase command passes. After validating the source, add
`--memory-phase runtime --source ../seadex-scoring.rego` to measure the
already-validated runtime path, which passes the same gate.

The RSS gate requires exactly one job in a fresh test process. It checks both
loaded-engine and post-batch resident memory against the pre-source baseline;
passing correctness checks alone does not pass this gate. The default
`--memory-phase installation` includes rule validation and then engine loading
in the same process. `--memory-phase runtime` measures loading already-validated
rules; always run the installation validation separately as well. Use
`--source ../seadex-scoring.rego` for runtime measurement to avoid counting JSON
pack-envelope parsing. Concurrent evaluators and peak live allocations are
reported separately. Omit the RSS flag for correctness-only validation.

Reports are stored under `validation/`. To regenerate the engine corpus:

```sh
SEADEX_ENGINE_CORPUS_DIR=/tmp/seadex-corpus \
SEADEX_FULL_SNAPSHOT=snapshot.json.gz \
go test -run 'Test(Encoding)?EngineCorpus' -count=1
```

Set `SEADEX_EXHAUSTIVE_CORPUS=1` as well to enumerate every strict and tolerant
accepted key and every strict collision. This produces 148,651 cases for the
included snapshot. Use the smaller sampled corpus for memory comparisons;
preloading the exhaustive cases changes the process's allocation baseline.

All 148,651 exhaustive cases and all 191 independent adversarial cases pass,
including equality between fresh and reused evaluator results, with no
unexpected bonuses or score stacking. Go unit tests, `go vet`, and deterministic
regeneration checks also pass.

The corpus writes harness job files whose source paths are consumed by the
validation command above. It includes 154 independent matching fixtures,
37 independently authored encoding cases, and 3,462 sampled full-snapshot
cases. The exhaustive corpus also restores one video extension on each stored
strict stem, including upstream filenames with a doubled extension.

The local host integration passes Rust formatting, Clippy for all
targets/features of both changed crates, and all 3,441 application/rules
Nextest tests. Two existing ignored tests remain excluded:
`profile_real_media_root_nfo_parsing` and
`bench_eval_rule_scaling_against_legacy_query_loop`. No test was disabled.

The catalog manifest sets `min_scryer_version` to `0.20.0`. That host version
must include the general rule-engine changes used for the measurements below;
the version gate alone does not implement those changes.

The separately validated host integration raises policy limits to 16 MiB and
200,000 lines while retaining the default 1,024-column lexer limit. It reuses
one evaluator for the sequential candidates and streamed pages within each
search, with a separate owned rules snapshot for each search. This work did
not modify the original checkout or running instances. The full pack requires
these host source-limit changes; it exceeds the original 1 MiB / 20,000-line
limits. No dependency, input schema, database, or indexer changes are needed.

Two general allocation fixes also apply to every community rule: package
rewriting builds one output buffer, and validation inspects the already-parsed
module instead of creating a second syntax tree. There are no SeaDex-specific
host functions or native lookup helpers.

Measured with the full snapshot, the 3,462-case reused runtime batch took
6,002.5 ms with 4.898 ms p95 evaluation; fresh evaluators took 5,886.1 ms.
Package rewriting took 2.81 ms, parse/build took 9.06 ms, and first evaluation
took 1.05 ms. These are local optimized rule-engine measurements, not
end-to-end search latency. See `validation/runtime-results.json`.

The memory measurement subtracts the 10.45 MiB process baseline before source
loading. It includes shared source/data, engine state, and allocator retention;
it is not a per-release allocation or a measured RSS peak.

| Measurement | Additional RSS |
| --- | ---: |
| Fresh-load runtime, engine loaded | 12.20 MiB |
| Fresh-load runtime, after reused batch | 14.55 MiB |
| Fresh-load runtime, four prepared evaluators | 14.69 MiB |
| Fresh-load runtime, sixteen prepared evaluators | 16.39 MiB |
| Validation then loading, engine loaded | 16.52 MiB |
| Validation then loading, after reused batch | 18.12 MiB |

Evaluators share immutable policy and retain separate mutable evaluation state.
The runtime report skips validation explicitly; correctness is established by
the separate installation-phase run in `validation/full-results.json`, which
passes all cases and the RSS gate. That run spent 10.80 ms in validation and
7.80 ms in parse/build. It does not measure the complete application import
request or JSON pack-envelope parsing. The 25 MiB limit holds for both recorded
lifecycles, not every concurrency scenario.

The canonical host calls `eval_rule`; parsing and building occur as the rules
engine is built, while lazy preparation occurs on a fresh evaluator. The
harness measures fresh evaluators and sequential batch reuse separately.

The pack is a regenerated snapshot, not a live synchronization mechanism. A
name match is release-name evidence only; it does not verify an identical
torrent or Usenet payload. An info hash or torrent ID match does identify the
torrent. A torrent size match rests on the exact size and the group.
