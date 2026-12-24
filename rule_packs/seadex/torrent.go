package main

import (
	"math"
	"net/url"
	"regexp"
	"strconv"
)

const (
	skippedTorrentLink = "tracker_link_names_no_torrent"

	animeBytesHost = "animebytes.tv"
	nyaaHost       = "nyaa.si"
)

var (
	animeBytesTorrentPath = regexp.MustCompile(`^/torrent/([0-9]+)(?:/.*)?$`)
	nyaaTorrentPath       = regexp.MustCompile(`^/view/([0-9]+)/?$`)
)

// numbersTorrents reports whether a tracker's links carry a torrent ID that a
// host states for its candidates too.
func (tracker Tracker) numbersTorrents() bool {
	return tracker == trackerAnimeBytes || tracker == trackerNyaa
}

// torrentID reads the ID of the one torrent a SeaDex link names on its own
// tracker. SeaDex lists AnimeBytes links without a host. A link to another
// host, or without exactly one ID, names none.
func (release Release) torrentID() string {
	link, err := url.Parse(release.URL)
	if err != nil {
		return ""
	}
	switch release.Tracker {
	case trackerAnimeBytes:
		if link.Host != "" && link.Hostname() != animeBytesHost {
			return ""
		}
		if match := animeBytesTorrentPath.FindStringSubmatch(link.Path); match != nil {
			return decimalID(match[1])
		}
		if ids := link.Query()["torrentid"]; link.Path == "/torrents.php" && len(ids) == 1 {
			return decimalID(ids[0])
		}
	case trackerNyaa:
		if link.Hostname() != nyaaHost {
			return ""
		}
		if match := nyaaTorrentPath.FindStringSubmatch(link.Path); match != nil {
			return decimalID(match[1])
		}
	}
	return ""
}

// sizeKey names a torrent by its exact size and its group. Only a release whose
// info hash SeaDex withholds needs one.
func (release Release) sizeKey() string {
	group := groupSignature(release.Group)
	if release.InfoHash != "" || group == "" {
		return ""
	}
	var total int64
	for _, file := range release.Files {
		if file.Size <= 0 || file.Size > math.MaxInt64-total {
			return ""
		}
		total += file.Size
	}
	// The policy selects a bucket by the first two digits.
	if total < 10 {
		return ""
	}
	return strconv.FormatInt(total, 10) + "|" + group
}

func collapseTorrentSizes(buckets map[string][]sourceCandidate, report *MatchReport) map[string]int {
	accepted := map[string]int{}
	for key, candidates := range buckets {
		accepted[key] = report.lowerScore(key, "torrent_size", sortedCandidates(candidates))
	}
	return accepted
}

// decimalID spells an ID as the host does: decimal digits, no leading zeros,
// within 32 bits.
func decimalID(value string) string {
	id, err := strconv.ParseUint(value, 10, 32)
	if err != nil || id == 0 {
		return ""
	}
	return strconv.FormatUint(id, 10)
}

// torrentKey names one torrent on one tracker.
type torrentKey struct {
	tracker Tracker
	id      string
}

func (key torrentKey) String() string { return string(key.tracker) + "/" + key.id }

// One ID on one tracker is one torrent, so its sources can only disagree about
// the level.
func collapseTorrentIDs(buckets map[torrentKey][]sourceCandidate, report *MatchReport) map[Tracker]map[string]int {
	accepted := map[Tracker]map[string]int{}
	for key, candidates := range buckets {
		if accepted[key.tracker] == nil {
			accepted[key.tracker] = map[string]int{}
		}
		accepted[key.tracker][key.id] = report.lowerScore(key.String(), "torrent_id", sortedCandidates(candidates))
	}
	return accepted
}

func countTorrentIDs(tables map[Tracker]map[string]int) int {
	total := 0
	for _, ids := range tables {
		total += len(ids)
	}
	return total
}
