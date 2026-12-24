package main

import (
	"encoding/json"
	"fmt"
	"math"
	"reflect"
	"strings"
	"testing"
)

func TestTorrentIDComesFromTheTrackersOwnLink(t *testing.T) {
	for _, test := range []struct {
		tracker  Tracker
		url      string
		expected string
	}{
		{trackerAnimeBytes, "/torrents.php?id=12&torrentid=3456", "3456"},
		{trackerAnimeBytes, "/torrents.php?id=12&torrentid=3456#3456", "3456"},
		{trackerAnimeBytes, "https://animebytes.tv/torrents.php?torrentid=03456", "3456"},
		{trackerAnimeBytes, "https://animebytes.tv/torrent/3456/group", "3456"},
		{trackerAnimeBytes, "/torrents.php?id=12", ""},
		{trackerAnimeBytes, "/torrents.php?torrentid=1&torrentid=2", ""},
		{trackerAnimeBytes, "/torrents.php?torrentid=0", ""},
		{trackerAnimeBytes, "/torrents.php?torrentid=99999999999", ""},
		{trackerAnimeBytes, "https://example.test/torrents.php?torrentid=3456", ""},
		{trackerAnimeBytes, "https://nyaa.si/view/3456", ""},
		{trackerNyaa, "https://nyaa.si/view/3456", "3456"},
		{trackerNyaa, "https://nyaa.si/user/3456", ""},
		{trackerNyaa, "/view/3456", ""},
		{trackerNyaa, "https://sukebei.nyaa.si/view/3456", ""},
		{"rutracker", "https://rutracker.org/forum/viewtopic.php?t=3456", ""},
		{trackerNyaa, "", ""},
		{trackerNyaa, "https://nyaa.si/%zz", ""},
	} {
		if got := (Release{Tracker: test.tracker, URL: test.url}).torrentID(); got != test.expected {
			t.Errorf("%s %q names torrent %q, want %q", test.tracker, test.url, got, test.expected)
		}
	}
}

func TestTorrentIDsAwardTheLowerLevelPerTracker(t *testing.T) {
	release := func(id string, tracker Tracker, url string, best bool) Release {
		result := batchRelease(id, "Good", best, []File{})
		result.Tracker, result.URL = tracker, url
		return result
	}
	tables, report := compileBatchFixture(t,
		release("a", trackerAnimeBytes, "/torrents.php?torrentid=70", true),
		release("b", trackerNyaa, "https://nyaa.si/view/70", false),
		release("c", trackerAnimeBytes, "/torrents.php?torrentid=81", true),
		release("d", trackerAnimeBytes, "/torrents.php?torrentid=81", false),
		release("e", trackerAnimeBytes, "/torrents.php?id=9", true),
		release("f", "rutracker", "https://rutracker.org/forum/viewtopic.php?t=70", true))
	want := map[Tracker]map[string]int{trackerAnimeBytes: {"70": 400, "81": 200}, trackerNyaa: {"70": 200}}
	if !reflect.DeepEqual(tables.TorrentID, want) || report.Provenance.TorrentIDKeys != 3 {
		t.Fatalf("torrent IDs = %#v, total %d", tables.TorrentID, report.Provenance.TorrentIDKeys)
	}
	if len(report.LowerLevel) != 1 || report.LowerLevel[0].Key != "animebytes/81" {
		t.Fatalf("the lower level was not reported: %#v", report.LowerLevel)
	}
	skipped := []string{}
	for _, item := range report.Skipped {
		if item.Reason == skippedTorrentLink {
			skipped = append(skipped, item.ReleaseID)
		}
	}
	if !reflect.DeepEqual(skipped, []string{"e"}) {
		t.Fatalf("skipped links = %v", skipped)
	}
}

func TestTorrentSizesNameWithheldReleasesOnly(t *testing.T) {
	release := func(id, group, hash string, best bool, sizes ...int64) Release {
		files := []File{}
		for index, size := range sizes {
			files = append(files, File{Name: fmt.Sprintf("notes %s %d.txt", id, index), Size: size})
		}
		result := batchRelease(id, group, best, files)
		result.InfoHash = hash
		return result
	}
	tables, report := compileBatchFixture(t,
		release("a", "Good-Subs", "", true, 700, 34),
		release("b", "Good Subs", "", false, 734),
		release("c", "Other", "", true, 734),
		release("d", "Hashed", strings.Repeat("a", 40), true, 500),
		release("e", "", "", true, 500),
		release("f", "Empty", "", true),
		release("g", "Unknown", "", true, 500, 0),
		release("h", "Huge", "", true, math.MaxInt64, 1))
	want := map[string]int{"734|goodsubs": 200, "734|other": 400}
	if !reflect.DeepEqual(tables.TorrentSize, want) || report.Provenance.TorrentSizeKeys != 2 {
		t.Fatalf("torrent sizes = %#v, total %d", tables.TorrentSize, report.Provenance.TorrentSizeKeys)
	}
}

func TestSnapshotKeepsWhatSeaDexStates(t *testing.T) {
	entry := rawFixture("entry-a", "release-a")
	entry["incomplete"], entry["comparison"] = true, "https://compare.example.test/a"
	raw := entry["expand"].(map[string]any)["trs"].([]any)[0].(map[string]any)
	raw["tracker"], raw["url"], raw["groupedUrl"] = "AB", "/torrents.php?id=1&torrentid=2", "https://example.test/group"
	raw["tags"], raw["dualAudio"] = []string{"VFR", "Broken", "VFR"}, true
	normalize := func(value any) (Snapshot, []byte, error) {
		data, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		snapshot, err := normalizeSnapshot(data)
		return snapshot, data, err
	}
	snapshot, _, err := normalize([]any{entry})
	if err != nil {
		t.Fatal(err)
	}
	reloaded, data, err := normalize(snapshot)
	if err != nil {
		t.Fatal(err)
	}
	for _, kept := range []Entry{snapshot.Entries[0], reloaded.Entries[0]} {
		release := kept.Releases[0]
		if !kept.Incomplete || kept.Comparison != "https://compare.example.test/a" || release.URL != "/torrents.php?id=1&torrentid=2" ||
			release.GroupedURL != "https://example.test/group" || !release.DualAudio || !reflect.DeepEqual(release.Tags, []string{"Broken", "VFR"}) {
			t.Fatalf("entry lost a field: %#v", kept)
		}
	}
	for _, change := range [][2]string{
		{`"tags":["Broken","VFR"]`, `"tags":null`}, {`"tags":["Broken","VFR"]`, `"tags":[null]`},
		{`"dual_audio":true`, `"dual_audio":"yes"`}, {`"incomplete":true`, `"incomplete":null`},
		{`"url":"/torrents.php`, `"url":7,"other":"`},
	} {
		if !strings.Contains(string(data), change[0]) {
			t.Fatalf("normalized form lacks %s", change[0])
		}
		if _, err := normalizeSnapshot([]byte(strings.Replace(string(data), change[0], change[1], 1))); err == nil {
			t.Errorf("accepted %s", change[1])
		}
	}
	for _, field := range []string{"url", "groupedUrl", "tags", "dualAudio"} {
		raw[field] = nil
	}
	entry["incomplete"], entry["comparison"] = nil, nil
	if _, _, err := normalize([]any{entry}); err != nil {
		t.Fatal("null optional fields:", err)
	}
	raw["tags"] = "Broken"
	if _, _, err := normalize([]any{entry}); err == nil {
		t.Fatal("accepted tags that are not a list")
	}
}
