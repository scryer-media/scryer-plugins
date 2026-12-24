package main

import (
	"crypto/sha256"
	"fmt"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
)

const (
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

	// A number between the title and the technical part, without a dash.
	bareEpisode    = regexp.MustCompile(`^(.*[^ ._-])[ ._]+0*([0-9]{1,4})(v[0-9]+)?[ ._]*$`)
	episodeVersion = regexp.MustCompile(`^v[0-9]+`)
	asciiWord      = regexp.MustCompile(`[a-z0-9]+`)

	// The markers of the extras a season comes with. A season can stand before
	// one, as in "S01NCOP".
	creditlessToken = regexp.MustCompile(`^(?:creditless|(?:s[0-9]{1,2})?nc(?:op|ed|oped)[0-9]*[a-z]?(?:v[0-9]+)?)$`)
	shortExtraToken = regexp.MustCompile(`^(?:s[0-9]{1,2})?(?:op|ed|sp|pv|cm)(?:s|[0-9]+[a-z]?)?(?:v[0-9]+)?$`)
	revisionToken   = regexp.MustCompile(`^(?:v[0-9]+|repack|proper|rerip)$`)

	// One season or one episode range inside a batch title. policy.rego holds
	// the same two expressions.
	batchSeason = regexp.MustCompile(`^(.*?)(?:^|[^a-z0-9])(?:s|season[ ._]?)0*([0-9]{1,2})((?:[^a-z0-9].*)?)$`)
	batchRange  = regexp.MustCompile(`^(.*?)(?:^|[^a-z0-9])0*([0-9]{1,4}) ?[-~] ?0*([0-9]{1,4})((?:[^a-z0-9].*)?)$`)
)

var extraTokens = map[string]bool{"menu": true, "menus": true, "preview": true, "previews": true}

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
	template string // everything but the episode number and the episode's title
	base     string // group, title, season and technical tokens
	title    string
	season   int
	seasoned bool
	episode  int
	named    []string // the tokens of the episode's title
	tail     string   // version and technical part
}

// episodeStem is the part of a file name the episode expressions read.
func episodeStem(name, group string) string {
	stem := crcBracket.ReplaceAllString(stripEdgeGroup(releaseStem(name), group), "")
	return strings.TrimSpace(strictWhitespace.ReplaceAllString(stem, " "))
}

func isTechnicalToken(token string) bool {
	return technicalTokens[token] || listingSources[token] != "" || listingCodecs[token] != "" || listingResolution(token) != ""
}

// technicalStart is the position of the first resolution, source or codec
// token, or -1.
func technicalStart(value string) int {
	spans := asciiWord.FindAllStringIndex(value, -1)
	for index, span := range spans {
		token := value[span[0]:span[1]]
		if isTechnicalToken(token) {
			return span[0]
		}
		if index+1 < len(spans) {
			next := value[spans[index+1][0]:spans[index+1][1]]
			if (token == "blu" && next == "ray") || (token == "h" && (next == "264" || next == "265")) {
				return span[0]
			}
		}
	}
	return -1
}

// splitTechnical cuts a name before its first bracket or technical token. It
// reports false when the name has neither.
func splitTechnical(value string) (string, string, bool) {
	start := technicalStart(value)
	if bracket := strings.IndexAny(value, "[("); bracket >= 0 && (start < 0 || bracket < start) {
		start = bracket
	}
	if start < 0 {
		return "", value, false
	}
	return value[:start], value[start:], true
}

func isEpisodeEvidence(name, group string) bool {
	return hasEdgeGroup(name, group) && isASCIITolerantEvidence(name, group) && hasTitleEvidence(name, group)
}

func parseEpisodeFile(name, group string) (episodeFile, bool) {
	if !isEpisodeEvidence(name, group) {
		return episodeFile{}, false
	}
	stem := episodeStem(name, group)
	result := episodeFile{}
	var episodeText, tail string
	if match := seasonEpisode.FindStringSubmatch(stem); match != nil {
		season, err := strconv.Atoi(match[2])
		if err != nil {
			return episodeFile{}, false
		}
		result.seasoned, result.season = true, season
		result.title, episodeText, tail = match[1], match[3], match[4]
	} else if match := plainEpisode.FindStringSubmatch(stem); match != nil {
		result.title, episodeText, tail = match[1], match[2], match[3]
	} else {
		return episodeFile{}, false
	}
	version := episodeVersion.FindString(tail)
	named, technical, _ := splitTechnical(tail[len(version):])
	result.named = asciiWord.FindAllString(named, -1)
	return result.finish(group, episodeText, version, technical)
}

// parseBareEpisodeFile reads a number that only spaces separate from the title,
// as in "Show 05 [1080p]". One such name cannot show that the number is an
// episode and not a part of the title, so deriveBatch asks more of the release.
func parseBareEpisodeFile(name, group string) (episodeFile, bool) {
	if !isEpisodeEvidence(name, group) {
		return episodeFile{}, false
	}
	head, technical, found := splitTechnical(episodeStem(name, group))
	match := bareEpisode.FindStringSubmatch(head)
	if !found || match == nil {
		return episodeFile{}, false
	}
	return episodeFile{title: match[1]}.finish(group, match[2], match[3], technical)
}

func parseAnyEpisodeFile(name, group string) (episodeFile, bool) {
	if parsed, ok := parseEpisodeFile(name, group); ok {
		return parsed, true
	}
	return parseBareEpisodeFile(name, group)
}

func (file episodeFile) finish(group, episodeText, version, technical string) (episodeFile, bool) {
	episode, err := strconv.Atoi(episodeText)
	if err != nil || !asciiLetter.MatchString(compactTitle(file.title)) {
		return episodeFile{}, false
	}
	file.episode = episode
	file.tail = version + " " + technical
	file.template = fmt.Sprintf("%s\x00%t\x00%d\x00%t\x00%s", file.title, file.seasoned, file.season, len(file.named) > 0, file.tail)
	span := ""
	if file.seasoned {
		span = "s" + strconv.Itoa(file.season)
	}
	file.base = joinBatchKey(groupSignature(group), file.title, span, technicalKey(file.tail))
	return file, true
}

// isSetExtra reports a video that comes with a season but is not part of its
// run: a creditless opening or ending, a menu, a preview, a commercial or a
// special.
func isSetExtra(name, group string) bool {
	if parsed, ok := parseEpisodeFile(name, group); ok {
		if parsed.seasoned && parsed.season == 0 {
			return true
		}
		creditless := false
		for _, token := range parsed.named {
			if !creditlessToken.MatchString(token) && !shortExtraToken.MatchString(token) && !numericToken.MatchString(token) {
				creditless = false
				break
			}
			creditless = creditless || creditlessToken.MatchString(token)
		}
		// In "Show - Menu - 01" the number counts the menus.
		return creditless || (!parsed.seasoned && endsInExtraToken(asciiWord.FindAllString(parsed.title, -1)))
	}
	stem := episodeStem(name, group)
	if start := technicalStart(stem); start >= 0 {
		stem = stem[:start]
	}
	tokens := asciiWord.FindAllString(stem, -1)
	return slices.ContainsFunc(tokens, isLongExtraToken) || endsInExtraToken(tokens)
}

func isLongExtraToken(token string) bool {
	return creditlessToken.MatchString(token) || extraTokens[token]
}

// endsInExtraToken looks past the extra's own number. The short markers are
// also words of a title, so only the last word counts.
func endsInExtraToken(tokens []string) bool {
	for _, token := range slices.Backward(tokens) {
		if len(token) > 1 && !numericToken.MatchString(token) && !versionToken.MatchString(token) {
			return isLongExtraToken(token) || shortExtraToken.MatchString(token)
		}
	}
	return false
}

type releaseIdentity [sha256.Size]byte

type batchSource struct {
	entry    Entry
	release  Release
	score    int
	files    []File
	derived  derivedBatch
	refusal  string // why there is no derived batch
	identity releaseIdentity
}

func newBatchSource(entry Entry, release Release, score int, files []File) batchSource {
	source := batchSource{entry: entry, release: release, score: score, files: files}
	source.derived, source.refusal = deriveBatch(files, release.Group)
	source.identity = source.identify()
	return source
}

// identify separates releases that would share a key. Two listings of the same
// episodes, as when one release is on two trackers or under two entries, are
// equal, whatever extras each carries.
func (source batchSource) identify() releaseIdentity {
	episodes := source.derived.episodes
	if source.refusal != "" {
		episodes = source.files
	}
	files := make([]string, 0, len(episodes))
	for _, file := range episodes {
		files = append(files, fmt.Sprintf("%s\x00%d", strictSignature(file.Name), file.Size))
	}
	sort.Strings(files)
	return sha256.Sum256([]byte(strings.TrimSpace(strings.ToLower(source.release.Group)) + "\x00" + strings.Join(files, "\x01")))
}

func (source batchSource) candidate() sourceCandidate {
	return sourceCandidate{
		aniListID: source.entry.AniListID, entryID: source.entry.ID, releaseID: source.release.ID,
		score: source.score, source: "release", sourceName: source.release.Group,
	}
}

// derivedBatch is the one file name template behind a release's episodes.
type derivedBatch struct {
	key      string
	base     string
	first    episodeFile
	lowest   int
	episodes []File
}

// mainFiles leaves out a release's extras. A show's own name can look like an
// extra, so a release with nothing else keeps every file.
func mainFiles(files []File, group string) []File {
	main := make([]File, 0, len(files))
	for _, file := range files {
		if !isSetExtra(file.Name, group) {
			main = append(main, file)
		}
	}
	if len(main) == 0 {
		return files
	}
	return main
}

// deriveBatch returns the template a release's files support, or why there is
// none. Only a complete run of episodes from one file name template qualifies.
func deriveBatch(files []File, group string) (derivedBatch, string) {
	main := mainFiles(files, group)
	parsed := make([]episodeFile, 0, len(main))
	parse, bare := parseEpisodeFile, false
	if len(main) > 0 {
		if _, ok := parseEpisodeFile(main[0].Name, group); !ok {
			parse, bare = parseBareEpisodeFile, true
		}
	}
	for _, file := range main {
		episode, ok := parse(file.Name, group)
		if !ok || (len(parsed) > 0 && episode.template != parsed[0].template) {
			return derivedBatch{}, skippedBatchTemplate
		}
		parsed = append(parsed, episode)
	}
	if len(parsed) == 0 {
		return derivedBatch{}, skippedBatchTemplate
	}
	first := parsed[0]
	episodes := map[int]bool{}
	lowest, highest := first.episode, first.episode
	for _, file := range parsed {
		if episodes[file.episode] {
			return derivedBatch{}, skippedBatchEpisodes
		}
		episodes[file.episode] = true
		lowest, highest = min(lowest, file.episode), max(highest, file.episode)
	}
	if len(episodes) < 2 || highest-lowest+1 != len(episodes) {
		return derivedBatch{}, skippedBatchEpisodes
	}
	// A season title promises the season from its start. A range states its own
	// bounds, so any run is exact, but bare numbers that start later can be part
	// of the titles.
	if (first.seasoned || bare) && lowest > 1 || first.seasoned && first.season == 0 {
		return derivedBatch{}, skippedBatchEpisodes
	}
	// What every episode title repeats can describe the release, so the key
	// states it too. A revision of single episodes is not a title.
	shared := first.named
	for _, file := range parsed[1:] {
		shared = slices.DeleteFunc(slices.Clone(shared), func(token string) bool { return !slices.Contains(file.named, token) })
	}
	for _, file := range parsed {
		for _, token := range file.named {
			if revisionToken.MatchString(token) && !slices.Contains(shared, token) {
				return derivedBatch{}, skippedBatchTemplate
			}
		}
	}
	technical := technicalKey(strings.Join(shared, " ") + " " + first.tail)
	if !hasTechnicalEvidence(technical) {
		return derivedBatch{}, skippedBatchTechnical
	}
	span := "s" + strconv.Itoa(first.season)
	if !first.seasoned {
		span = fmt.Sprintf("%d-%d", lowest, highest)
	}
	key := joinBatchKey(groupSignature(group), first.title, span, technical)
	return derivedBatch{key: key, base: first.base, first: first, lowest: lowest, episodes: main}, ""
}

func compileBatches(sources []batchSource, strictBuckets map[string][]sourceCandidate, report *MatchReport) map[string]int {
	accepted := map[string]int{}
	buckets := map[string][]batchSource{}
	// Files outside any derived run can still show that a key is shared.
	loose := map[string][]batchSource{}
	for _, source := range sources {
		episodes := map[string]bool{}
		if len(source.files) > 1 && source.refusal != "" {
			report.Skipped = append(report.Skipped, SkippedMatch{EntryID: source.entry.ID, ReleaseID: source.release.ID, Reason: source.refusal})
		} else if len(source.files) > 1 {
			buckets[source.derived.key] = append(buckets[source.derived.key], source)
			for _, file := range source.derived.episodes {
				episodes[file.Name] = true
			}
		}
		seen := map[string]bool{}
		for _, file := range source.files {
			if episodes[file.Name] {
				continue
			}
			if parsed, ok := parseAnyEpisodeFile(file.Name, source.release.Group); ok && !seen[parsed.base] {
				seen[parsed.base] = true
				loose[parsed.base] = append(loose[parsed.base], source)
			}
		}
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
		first := bucket[0]
		reason := ""
		candidates := make([]sourceCandidate, 0, len(bucket))
		for _, source := range bucket {
			if source.identity != first.identity {
				reason = ambiguousBatchIdentity
			}
			candidates = append(candidates, source.candidate())
		}
		if reason == "" {
			for _, source := range loose[first.derived.base] {
				// A release's own extras come with the batch the key names.
				if source.identity != first.identity {
					reason = ambiguousBatchUnqualified
					candidates = append(candidates, source.candidate())
				}
			}
		}
		if others := strictSources[key]; reason == "" && len(others) > 0 {
			reason = ambiguousBatchStrictSource
			candidates = append(candidates, others...)
		}
		if reason != "" {
			report.Ambiguous = append(report.Ambiguous, ambiguousMatch(key, "batch", reason, sortedCandidates(candidates)))
			continue
		}
		accepted[key] = report.lowerScore(key, "batch", sortedCandidates(candidates))
	}
	return accepted
}

// One hash is one torrent, so its sources can only disagree about the level.
func collapseInfoHashes(buckets map[string][]sourceCandidate, report *MatchReport) map[string]int {
	accepted := map[string]int{}
	for _, key := range sortedCandidateKeys(buckets) {
		accepted[key] = report.lowerScore(key, "info_hash", sortedCandidates(buckets[key]))
	}
	return accepted
}
