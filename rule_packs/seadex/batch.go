package main

import (
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

const (
	ambiguousInfoHash          = "info_hash_has_conflicting_recommendation_levels"
	ambiguousBatchIdentity     = "batch_key_shared_by_different_releases"
	ambiguousBatchUnqualified  = "batch_key_shared_with_release_without_one_file_template"
	ambiguousBatchStrictSource = "batch_key_collides_with_strict_key"

	skippedBatchTemplate  = "batch_files_do_not_share_one_template"
	skippedBatchEpisodes  = "batch_episodes_are_not_one_complete_run"
	skippedBatchTechnical = "batch_template_lacks_technical_evidence"
)

var (
	infoHashPattern = regexp.MustCompile(`^[0-9a-f]{40}$`)
	asciiLetter     = regexp.MustCompile(`[a-z]`)

	// One numbered episode inside a file stem. The season form wins; the plain
	// form needs the " - 01" separator, so a number in the title is not an episode.
	seasonEpisode = regexp.MustCompile(`^(.*?)(?:^|[^a-z0-9])s0*([0-9]{1,2})e0*([0-9]{1,4})((?:v[0-9]+)?(?:[^a-z0-9].*)?)$`)
	plainEpisode  = regexp.MustCompile(`^(.*?)[ _]-[ _]0*([0-9]{1,4})((?:v[0-9]+)?(?:[^a-z0-9].*)?)$`)

	// One season or one episode range inside a batch title. policy.rego holds
	// the same two expressions.
	batchSeason = regexp.MustCompile(`^(.*?)(?:^|[^a-z0-9])(?:s|season[ ._]?)0*([0-9]{1,2})((?:[^a-z0-9].*)?)$`)
	batchRange  = regexp.MustCompile(`^(.*?)(?:^|[^a-z0-9])0*([0-9]{1,4}) ?[-~] ?0*([0-9]{1,4})((?:[^a-z0-9].*)?)$`)
)

var batchFillerTokens = map[string]bool{"batch": true, "complete": true}

func normalizeInfoHash(value *string) string {
	if value == nil {
		return ""
	}
	hash := strings.ToLower(strings.TrimSpace(*value))
	if !infoHashPattern.MatchString(hash) {
		return ""
	}
	return hash
}

func compactTitle(value string) string {
	return nonASCIIAlphaNum.ReplaceAllString(value, "")
}

// technicalKey keeps every token after the season or range, so a batch that
// adds a season, an OVA or another source never shares a key.
func technicalKey(value string) string {
	set := map[string]bool{}
	for _, token := range strings.Fields(nonASCIIAlphaNum.ReplaceAllString(value, " ")) {
		if !batchFillerTokens[token] {
			set[token] = true
		}
	}
	return strings.Join(sortedMapKeys(set), " ")
}

func hasTechnicalEvidence(key string) bool {
	for _, token := range strings.Fields(key) {
		if technicalTokens[token] || resolutionToken.MatchString(token) {
			return true
		}
	}
	return false
}

// batchKey is the key policy.rego computes for a candidate title. The whole
// title is used, because a slash in a batch title belongs to the show's name.
func batchKey(title, group string) string {
	groupKey := groupSignature(group)
	stem := strings.TrimSpace(strings.ToLower(title))
	if groupKey == "" || !isASCII(title) || !isASCII(group) {
		return ""
	}
	remainder := stripEdgeGroup(stem, group)
	if remainder == stem {
		return ""
	}
	remainder = crcBracket.ReplaceAllString(remainder, "")
	if match := batchSeason.FindStringSubmatch(remainder); match != nil {
		return joinBatchKey(groupKey, match[1], "s"+match[2], technicalKey(match[3]))
	}
	if match := batchRange.FindStringSubmatch(remainder); match != nil {
		return joinBatchKey(groupKey, match[1], match[2]+"-"+match[3], technicalKey(match[4]))
	}
	return ""
}

func joinBatchKey(groupKey, title, span, technical string) string {
	return strings.Join([]string{groupKey, compactTitle(title), span, technical}, "|")
}

// episodeFile is one file name split around its episode number.
type episodeFile struct {
	template string // everything but the episode number
	base     string // group, title, season and technical tokens
	title    string
	season   int
	seasoned bool
	episode  int
	tail     string
}

func parseEpisodeFile(name, group string) (episodeFile, bool) {
	if !hasEdgeGroup(name, group) || !isASCIITolerantEvidence(name, group) || !hasTitleEvidence(name, group) {
		return episodeFile{}, false
	}
	stem := crcBracket.ReplaceAllString(stripEdgeGroup(releaseStem(name), group), "")
	stem = strings.TrimSpace(strictWhitespace.ReplaceAllString(stem, " "))
	result := episodeFile{}
	var episodeText string
	if match := seasonEpisode.FindStringSubmatch(stem); match != nil {
		season, err := strconv.Atoi(match[2])
		if err != nil {
			return episodeFile{}, false
		}
		result.seasoned, result.season = true, season
		result.title, episodeText, result.tail = match[1], match[3], match[4]
	} else if match := plainEpisode.FindStringSubmatch(stem); match != nil {
		result.title, episodeText, result.tail = match[1], match[2], match[3]
	} else {
		return episodeFile{}, false
	}
	episode, err := strconv.Atoi(episodeText)
	if err != nil || !asciiLetter.MatchString(compactTitle(result.title)) {
		return episodeFile{}, false
	}
	result.episode = episode
	result.template = fmt.Sprintf("%s\x00%t\x00%d\x00%s", result.title, result.seasoned, result.season, result.tail)
	span := ""
	if result.seasoned {
		span = "s" + strconv.Itoa(result.season)
	}
	result.base = joinBatchKey(groupSignature(group), result.title, span, technicalKey(result.tail))
	return result, true
}

type batchSource struct {
	entry   Entry
	release Release
	score   int
	files   []File
}

// identity separates releases that would share a key. Two listings of the same
// files at the same level, as when one release is on two trackers, are equal.
func (source batchSource) identity() string {
	files := make([]string, 0, len(source.files))
	for _, file := range source.files {
		files = append(files, fmt.Sprintf("%s\x00%d", strictSignature(file.Name), file.Size))
	}
	sort.Strings(files)
	return fmt.Sprintf("%d\x00%d\x00%s\x00%s", source.entry.AniListID, source.score,
		strings.TrimSpace(strings.ToLower(source.release.Group)), strings.Join(files, "\x01"))
}

func (source batchSource) candidate() sourceCandidate {
	return sourceCandidate{
		aniListID: source.entry.AniListID, entryID: source.entry.ID, releaseID: source.release.ID,
		score: source.score, source: "release", sourceName: source.release.Group,
	}
}

// derivedBatch is the one file name template behind a release's episodes.
type derivedBatch struct {
	key    string
	base   string
	first  episodeFile
	lowest int
}

// deriveBatch returns the template a release's files support, or why there is
// none. Only a complete run of episodes from one file name template qualifies.
func deriveBatch(source batchSource) (derivedBatch, string) {
	episodes := map[int]bool{}
	var first episodeFile
	for index, file := range source.files {
		parsed, ok := parseEpisodeFile(file.Name, source.release.Group)
		if !ok {
			return derivedBatch{}, skippedBatchTemplate
		}
		if index == 0 {
			first = parsed
		} else if parsed.template != first.template {
			return derivedBatch{}, skippedBatchTemplate
		}
		if episodes[parsed.episode] {
			return derivedBatch{}, skippedBatchEpisodes
		}
		episodes[parsed.episode] = true
	}
	lowest, highest := first.episode, first.episode
	for episode := range episodes {
		lowest, highest = min(lowest, episode), max(highest, episode)
	}
	if len(episodes) < 2 || highest-lowest+1 != len(episodes) {
		return derivedBatch{}, skippedBatchEpisodes
	}
	// A season title promises the season from its start. An unseasoned range
	// states its own bounds, so any run is exact.
	if first.seasoned && (lowest > 1 || first.season == 0) {
		return derivedBatch{}, skippedBatchEpisodes
	}
	technical := technicalKey(first.tail)
	if !hasTechnicalEvidence(technical) {
		return derivedBatch{}, skippedBatchTechnical
	}
	span := "s" + strconv.Itoa(first.season)
	if !first.seasoned {
		span = fmt.Sprintf("%d-%d", lowest, highest)
	}
	key := joinBatchKey(groupSignature(source.release.Group), first.title, span, technical)
	return derivedBatch{key: key, base: first.base, first: first, lowest: lowest}, ""
}

func compileBatches(sources []batchSource, strictBuckets map[string][]sourceCandidate) (map[string]int, []AmbiguousMatch, []SkippedMatch) {
	accepted := map[string]int{}
	ambiguous := []AmbiguousMatch{}
	skipped := []SkippedMatch{}
	buckets := map[string][]batchSource{}
	bases := map[string]string{}
	unqualified := map[string][]sourceCandidate{}
	for _, source := range sources {
		if len(source.files) < 2 {
			// A single file is no batch, but it can still show that a key is shared.
			for _, file := range source.files {
				if parsed, ok := parseEpisodeFile(file.Name, source.release.Group); ok {
					unqualified[parsed.base] = append(unqualified[parsed.base], source.candidate())
				}
			}
			continue
		}
		derived, reason := deriveBatch(source)
		if reason != "" {
			skipped = append(skipped, SkippedMatch{EntryID: source.entry.ID, ReleaseID: source.release.ID, Reason: reason})
			seen := map[string]bool{}
			for _, file := range source.files {
				if parsed, ok := parseEpisodeFile(file.Name, source.release.Group); ok && !seen[parsed.base] {
					seen[parsed.base] = true
					unqualified[parsed.base] = append(unqualified[parsed.base], source.candidate())
				}
			}
			continue
		}
		buckets[derived.key] = append(buckets[derived.key], source)
		bases[derived.key] = derived.base
	}
	strictSources := map[string][]sourceCandidate{}
	for _, candidates := range strictBuckets {
		for _, candidate := range candidates {
			title := releaseStem(candidate.sourceName)
			if key := batchKey(title, candidate.groupIdentity); key != "" {
				strictSources[key] = append(strictSources[key], candidate)
			}
		}
	}
	for _, key := range sortedMapKeys(buckets) {
		bucket := buckets[key]
		identities := map[string]bool{}
		candidates := make([]sourceCandidate, 0, len(bucket))
		for _, source := range bucket {
			identities[source.identity()] = true
			candidates = append(candidates, source.candidate())
		}
		reason := ""
		if len(identities) > 1 {
			reason = ambiguousBatchIdentity
		} else if others := unqualified[bases[key]]; len(others) > 0 {
			reason = ambiguousBatchUnqualified
			candidates = append(candidates, others...)
		} else if others := strictSources[key]; len(others) > 0 {
			reason = ambiguousBatchStrictSource
			candidates = append(candidates, others...)
		}
		if reason != "" {
			ambiguous = append(ambiguous, ambiguousMatch(key, "batch", reason, sortedCandidates(candidates)))
			continue
		}
		accepted[key] = bucket[0].score
	}
	return accepted, ambiguous, skipped
}

func collapseInfoHashes(buckets map[string][]sourceCandidate) (map[string]int, map[string]bool, []AmbiguousMatch) {
	accepted := map[string]int{}
	collisions := map[string]bool{}
	ambiguous := []AmbiguousMatch{}
	for _, key := range sortedCandidateKeys(buckets) {
		candidates := sortedCandidates(buckets[key])
		agreed := true
		for _, candidate := range candidates[1:] {
			agreed = agreed && candidate.score == candidates[0].score
		}
		if agreed {
			accepted[key] = candidates[0].score
			continue
		}
		collisions[key] = true
		ambiguous = append(ambiguous, ambiguousMatch(key, "info_hash", ambiguousInfoHash, candidates))
	}
	return accepted, collisions, ambiguous
}
