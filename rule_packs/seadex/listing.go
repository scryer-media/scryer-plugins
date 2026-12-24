package main

import (
	"regexp"
	"slices"
	"strconv"
	"strings"
)

const (
	ambiguousListingIdentity = "tracker_listing_shared_by_different_releases"
	ambiguousListingSeason   = "tracker_listing_season_one_covers_other_seasons"
	ambiguousListingStrict   = "tracker_listing_collides_with_strict_key"

	skippedListingSeason    = "tracker_listing_season_is_not_certain"
	skippedListingFacts     = "tracker_listing_lacks_source_or_resolution"
	skippedListingConflicts = "tracker_listing_states_contradictory_facts"

	// unknownListingSeason marks a file name whose season tokens disagree.
	unknownListingSeason = -1
)

// Tracker is the lower-cased name of the tracker SeaDex lists a release on.
type Tracker string

const trackerAnimeBytes Tracker = "animebytes"

func normalizeTracker(value string) Tracker {
	name := strings.ToLower(strings.TrimSpace(value))
	if name == "ab" {
		return trackerAnimeBytes
	}
	return Tracker(name)
}

// policy.rego holds the same expressions and tables; a test compares them.
var (
	// A title an indexer builds from tracker properties: the group, the show, one
	// season, then nothing but bracketed properties.
	listingTitle = regexp.MustCompile(`^\[([^\[\]]+)\]([^\[\]]*[^a-z0-9\[\]])(?:s|season[ ._]?)0*([0-9]{1,2}) *((?:\[[^\[\]]+\])+)$`)
	// The property that names the group, as in "Softsubs (Group)".
	listingCredit        = regexp.MustCompile(`\[(?:softsubs|hardsubs|raw|translated)[^\[\]()]*\(([^\[\]()]*)\)`)
	listingParenthetical = regexp.MustCompile(`\([^()]*\)`)

	// A season at the end of the show's own name.
	listingSeasonSuffix  = regexp.MustCompile(`^(.*[^a-z0-9])(?:s|season[ ._]?)0*([0-9]{1,2})[^a-z0-9]*$`)
	listingSeasonOrdinal = regexp.MustCompile(`^(.*[^a-z0-9])0*([0-9]{1,2})(?:st|nd|rd|th)[ ._]season[^a-z0-9]*$`)

	listingScanlines = regexp.MustCompile(`^[0-9]{3,4}[pi]$`)
	listingFrameSize = regexp.MustCompile(`^([0-9]{3,4})x([0-9]{3,4})$`)
)

// "disc" is stated beside the disc's own source, so a disc image contradicts
// itself and never matches a file template.
var listingSources = map[string]string{
	"bd": "bd", "bdremux": "bd", "bdrip": "bd", "bluray": "bd", "brrip": "bd", "remux": "bd",
	"web": "web", "webdl": "web", "webrip": "web",
	"dvd": "dvd", "dvdrip": "dvd",
	"hdtv": "tv", "tv": "tv",
	"iso": "disc", "m2ts": "disc", "vob": "disc",
}

var listingCodecs = map[string]string{
	"av1": "av1",
	"avc": "h264", "h264": "h264", "x264": "h264",
	"h265": "h265", "hevc": "h265", "x265": "h265",
}

// A cropped frame keeps the name of the full frame of the same width.
var listingFrameWidths = map[string]string{"1280": "720p", "1920": "1080p", "3840": "2160p"}

var listingSpellings = [][2]string{
	{" blu ray ", " bluray "}, {" web dl ", " webdl "}, {" web rip ", " webrip "}, {" h 264 ", " h264 "}, {" h 265 ", " h265 "},
}

// listingFacts are the properties a file template and a tracker both state. An
// empty value is unstated. Remux is always stated: such a title says so
// whenever a file name does.
type listingFacts struct {
	source     string
	resolution string
	codec      string
	remux      bool
}

func listingTokens(value string) map[string]bool {
	padded := " " + strings.TrimSpace(nonASCIIAlphaNum.ReplaceAllString(value, " ")) + " "
	for _, spelling := range listingSpellings {
		padded = strings.ReplaceAll(padded, spelling[0], spelling[1])
	}
	tokens := map[string]bool{}
	for _, token := range strings.Fields(padded) {
		tokens[token] = true
	}
	return tokens
}

func listingResolution(token string) string {
	if listingScanlines.MatchString(token) {
		return token
	}
	if token == "4k" {
		return "2160p"
	}
	if match := listingFrameSize.FindStringSubmatch(token); match != nil {
		if resolution, ok := listingFrameWidths[match[1]]; ok {
			return resolution
		}
		return match[2] + "p"
	}
	return ""
}

// parseListingFacts leaves a fact with two different values unstated and
// reports false.
func parseListingFacts(value string) (listingFacts, bool) {
	tokens := listingTokens(value)
	consistent := true
	fact := func(classify func(string) string) string {
		stated := ""
		for token := range tokens {
			class := classify(token)
			if class == "" || class == stated {
				continue
			}
			if stated != "" {
				consistent = false
				return ""
			}
			stated = class
		}
		return stated
	}
	facts := listingFacts{remux: tokens["remux"] || tokens["bdremux"]}
	facts.source = fact(func(token string) string { return listingSources[token] })
	facts.resolution = fact(listingResolution)
	facts.codec = fact(func(token string) string { return listingCodecs[token] })
	return facts, consistent
}

func (facts listingFacts) compatible(other listingFacts) bool {
	agree := func(left, right string) bool { return left == "" || right == "" || left == right }
	return facts.remux == other.remux && agree(facts.source, other.source) &&
		agree(facts.resolution, other.resolution) && agree(facts.codec, other.codec)
}

func listingKey(groupKey, title string, season int, facts listingFacts) string {
	remux := ""
	if facts.remux {
		remux = "remux"
	}
	return strings.Join([]string{groupKey, title, "s" + strconv.Itoa(season), facts.source, facts.resolution, facts.codec, remux}, "|")
}

// splitListingSeason returns the compact title without a season at its end,
// that season, and whether the title names one.
func splitListingSeason(title string) (string, int, bool) {
	for _, pattern := range []*regexp.Regexp{listingSeasonSuffix, listingSeasonOrdinal} {
		if match := pattern.FindStringSubmatch(title); match != nil {
			season, err := strconv.Atoi(match[2])
			if err == nil {
				return compactTitle(match[1]), season, true
			}
		}
	}
	return compactTitle(title), 0, false
}

// listingKeys are the keys policy.rego looks up for a candidate title. A stored
// key holds only the facts its file template states, so a title is looked up
// with each fact kept or left out. A fact the template states and the title
// does not is never bridged.
func listingKeys(title string) []string {
	if !isASCII(title) {
		return nil
	}
	match := listingTitle.FindStringSubmatch(strings.TrimSpace(strings.ToLower(title)))
	if match == nil {
		return nil
	}
	groupKey := groupSignature(match[1])
	credited := false
	for _, credit := range listingCredit.FindAllStringSubmatch(match[4], -1) {
		credited = credited || groupSignature(credit[1]) == groupKey
	}
	season, err := strconv.Atoi(match[3])
	show, stated, named := splitListingSeason(match[2])
	if groupKey == "" || !credited || err != nil || !asciiLetter.MatchString(show) || (named && stated != season) {
		return nil
	}
	facts, consistent := parseListingFacts(listingParenthetical.ReplaceAllString(match[4], " "))
	if !consistent {
		return nil
	}
	keys := map[string]bool{}
	for _, source := range []string{facts.source, ""} {
		for _, resolution := range []string{facts.resolution, ""} {
			if source == "" && resolution == "" {
				continue
			}
			for _, codec := range []string{facts.codec, ""} {
				keys[listingKey(groupKey, show, season, listingFacts{source, resolution, codec, facts.remux})] = true
			}
		}
	}
	return sortedMapKeys(keys)
}

// listingShow is what one file name says about the listing it belongs to.
type listingShow struct {
	title      string
	season     int
	facts      listingFacts
	consistent bool
}

// A file without a season counts as season 1 unless the show's name ends in
// one, which is how the indexer labels such a torrent.
func (file episodeFile) listing() listingShow {
	title, stated, named := splitListingSeason(strings.TrimSpace(file.title))
	season := 1
	if named {
		season = stated
	}
	if file.seasoned {
		if named && stated != file.season {
			season = unknownListingSeason
		} else {
			season = file.season
		}
	}
	facts, consistent := parseListingFacts(file.tail)
	return listingShow{title: title, season: season, facts: facts, consistent: consistent}
}

// fileListing also reads a file that names a season but no episode.
func fileListing(name, group string) (listingShow, bool) {
	if parsed, ok := parseEpisodeFile(name, group); ok {
		return parsed.listing(), true
	}
	if !hasEdgeGroup(name, group) || !isASCIITolerantEvidence(name, group) {
		return listingShow{}, false
	}
	match := batchSeason.FindStringSubmatch(crcBracket.ReplaceAllString(stripEdgeGroup(releaseStem(name), group), ""))
	if match == nil {
		return listingShow{}, false
	}
	season, err := strconv.Atoi(match[2])
	if err != nil {
		return listingShow{}, false
	}
	return episodeFile{title: match[1], seasoned: true, season: season, tail: match[3]}.listing(), true
}

type listingSource struct {
	show      listingShow
	showKey   string
	identity  string
	candidate sourceCandidate
}

func deriveListing(source batchSource) (listingShow, string) {
	derived, reason := deriveBatch(source)
	if reason != "" {
		return listingShow{}, reason
	}
	show := derived.first.listing()
	if show.season < 1 || derived.lowest > 1 || !asciiLetter.MatchString(show.title) {
		return listingShow{}, skippedListingSeason
	}
	if !show.consistent {
		return listingShow{}, skippedListingConflicts
	}
	if show.facts.source == "" && show.facts.resolution == "" {
		return listingShow{}, skippedListingFacts
	}
	return show, ""
}

// compileListings makes one key for each release SeaDex lists on AnimeBytes
// without a hash. Every release of the snapshot, on any tracker, can show that
// such a key does not name one release.
func compileListings(sources []batchSource, strictBuckets map[string][]sourceCandidate, report *MatchReport) map[string]int {
	accepted := map[string]int{}
	listed := map[string][]listingSource{}
	wanted := map[string]bool{}
	for _, source := range sources {
		if source.release.Tracker != trackerAnimeBytes || source.release.InfoHash != "" || len(source.files) < 2 {
			continue
		}
		show, reason := deriveListing(source)
		if reason != "" {
			// compileBatches already reports a release without a file template.
			switch reason {
			case skippedListingSeason, skippedListingConflicts, skippedListingFacts:
				report.Skipped = append(report.Skipped, SkippedMatch{EntryID: source.entry.ID, ReleaseID: source.release.ID, Reason: reason})
			}
			continue
		}
		groupKey := groupSignature(source.release.Group)
		key := listingKey(groupKey, show.title, show.season, show.facts)
		showKey := groupKey + "|" + show.title
		wanted[showKey] = true
		listed[key] = append(listed[key], listingSource{show: show, showKey: showKey, identity: source.identity(), candidate: source.candidate()})
	}
	if len(listed) == 0 {
		return accepted
	}

	references := map[string][]listingSource{}
	for _, source := range sources {
		groupKey := groupSignature(source.release.Group)
		seen := map[listingShow]bool{}
		identity := ""
		for _, file := range source.files {
			show, ok := fileListing(file.Name, source.release.Group)
			showKey := groupKey + "|" + show.title
			if !ok || seen[show] || !wanted[showKey] {
				continue
			}
			seen[show] = true
			if identity == "" {
				identity = source.identity()
			}
			references[showKey] = append(references[showKey], listingSource{show: show, showKey: showKey, identity: identity, candidate: source.candidate()})
		}
	}
	strictSources := map[string][]sourceCandidate{}
	for _, candidates := range strictBuckets {
		for _, candidate := range candidates {
			for _, key := range listingKeys(releaseStem(candidate.sourceName)) {
				strictSources[key] = append(strictSources[key], candidate)
			}
		}
	}

	for _, key := range sortedMapKeys(listed) {
		bucket := listed[key]
		first := bucket[0]
		candidates := make([]sourceCandidate, 0, len(bucket))
		for _, source := range bucket {
			candidates = append(candidates, source.candidate)
		}
		same := slices.Clone(candidates)
		reason := ""
		for _, reference := range references[first.showKey] {
			if reference.identity == first.identity {
				// The same files on another tracker, possibly at another level.
				same = append(same, reference.candidate)
				continue
			}
			if !reference.show.facts.compatible(first.show.facts) {
				continue
			}
			switch {
			case reference.show.season == first.show.season || reference.show.season == unknownListingSeason:
				reason = ambiguousListingIdentity
			case first.show.season == 1:
				// The indexer can label any season S01.
				if reason == "" {
					reason = ambiguousListingSeason
				}
			default:
				continue
			}
			candidates = append(candidates, reference.candidate)
		}
		score := lowestScore(same)
		for _, candidate := range strictSources[key] {
			if candidate.score != score {
				if reason == "" {
					reason = ambiguousListingStrict
				}
				candidates = append(candidates, candidate)
			}
		}
		if reason != "" {
			report.Ambiguous = append(report.Ambiguous, ambiguousMatch(key, "tracker_listing", reason, uniqueCandidates(candidates)))
			continue
		}
		accepted[key] = report.lowerScore(key, "tracker_listing", uniqueCandidates(same))
	}
	return accepted
}

func uniqueCandidates(candidates []sourceCandidate) []sourceCandidate {
	seen := map[sourceCandidate]bool{}
	unique := []sourceCandidate{}
	for _, candidate := range candidates {
		if !seen[candidate] {
			seen[candidate] = true
			unique = append(unique, candidate)
		}
	}
	return sortedCandidates(unique)
}
