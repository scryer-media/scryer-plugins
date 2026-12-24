package main

import (
	"encoding/json"
	"fmt"
	"maps"
	"os"
	"strings"
	"testing"
)

func batchFiles(template string, first, last int, size int64) []File {
	files := []File{}
	for episode := first; episode <= last; episode++ {
		files = append(files, File{Name: fmt.Sprintf(template, episode), Size: size})
	}
	return files
}

func batchRelease(id, group string, best bool, files []File) Release {
	return Release{ID: id, Group: group, Best: best, UpdatedAt: "2026-01-01T00:00:00Z", Files: files}
}

func compileBatchFixture(t *testing.T, releases ...Release) (Tables, MatchReport) {
	t.Helper()
	tables, report, err := compileSnapshot(matcherSnapshot(releases...), Overrides{Releases: map[string]Override{}})
	if err != nil {
		t.Fatal(err)
	}
	return tables, report
}

func batchReasons(report MatchReport) map[string]bool {
	reasons := map[string]bool{}
	for _, item := range report.Ambiguous {
		if item.Kind == "batch" || item.Kind == "info_hash" || item.Kind == "tracker_listing" {
			reasons[item.Reason] = true
		}
	}
	for _, item := range report.Skipped {
		reasons[item.Reason] = true
	}
	return reasons
}

const spectreFiles = "InSpectre - S01E%02d [BD 1080p HEVC Opus] [Dual Audio] [uba].mkv"

func TestBatchKeyIsDerivedFromOneFileTemplate(t *testing.T) {
	// The same files on two trackers are one release.
	tables, _ := compileBatchFixture(t,
		batchRelease("public", "uba", true, batchFiles(spectreFiles, 1, 12, 10)),
		batchRelease("private", "uba", true, batchFiles(spectreFiles, 1, 12, 10)),
	)
	key := "uba|inspectre|s1|1080p audio bd dual hevc opus"
	if len(tables.Batch) != 1 || tables.Batch[key] != 400 {
		t.Fatalf("batch keys = %#v", tables.Batch)
	}
	for _, title := range []string{
		"[uba] In/Spectre S01 (BD 1080p HEVC Opus) [Dual Audio]",
		"[uba] InSpectre S01 (BD 1080p HEVC Opus) [Dual Audio]",
		"In/Spectre - Season 1 [BD 1080p HEVC Opus] [Dual Audio] [uba]",
	} {
		if got := batchKey(title, "uba"); got != key {
			t.Errorf("batchKey(%q) = %q", title, got)
		}
	}
	for _, title := range []string{
		"[uba] In/Spectre S02 (BD 1080p HEVC Opus) [Dual Audio]",
		"[uba] In/Spectre S01E01 (BD 1080p HEVC Opus) [Dual Audio]",
		"[uba] In/Spectre S01+S02 (BD 1080p HEVC Opus) [Dual Audio]",
		"[uba] In/Spectre (BD 1080p HEVC Opus) [Dual Audio]",
		"In/Spectre S01 (BD 1080p HEVC Opus) [Dual Audio]",
	} {
		if got := batchKey(title, "uba"); got == key {
			t.Errorf("%q must not match", title)
		}
	}
}

func TestUnseasonedBatchKeyStatesItsEpisodeRange(t *testing.T) {
	tables, _ := compileBatchFixture(t, batchRelease("a", "Good", false, batchFiles("[Good] Show - %02d (1080p).mkv", 13, 24, 1)))
	if len(tables.Batch) != 1 || tables.Batch["good|show|13-24|1080p"] != 200 {
		t.Fatalf("batch keys = %#v", tables.Batch)
	}
	if got := batchKey("[Good] Show (13-24) (1080p) [Batch]", "Good"); got != "good|show|13-24|1080p" {
		t.Fatalf("range title key = %q", got)
	}
}

func TestBatchKeysRefuseWeakOrConflictingEvidence(t *testing.T) {
	named := "Show.S01E%02d.1080p.BluRay-Good.mkv"
	unnamed := append(batchFiles(named, 1, 3, 1), File{Name: "Show.S01.OVA.1080p.BluRay-Good.mkv", Size: 1})
	later := batchFiles(named, 2, 3, 1)
	mainRun := batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1))
	tests := []struct {
		name, reason string
		releases     []Release
	}{
		{"unknown extra", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, unnamed)}},
		{"extras hide no hole", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, append(batchFiles(named, 1, 2, 1), File{Name: "Show.S01E04.1080p.BluRay-Good.mkv"}, File{Name: "Show.S01.NCED.1080p.BluRay-Good.mkv"}))}},
		{"numbered special is no missing episode", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, append(later, File{Name: "Show.S00E01.1080p.BluRay-Good.mkv"}))}},
		{"only extras", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Show NCOP [1080p].mkv"}, {Name: "[Good] Show NCED [1080p].mkv"}})}},
		{"titles without a technical boundary", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Show - 01 - Dusk.mkv"}, {Name: "[Good] Show - 02 - Dawn.mkv"}})}},
		{"title that holds a technical word", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.The.Web.1080p-Good.mkv"}, {Name: "Show.S01E02.Dawn.1080p-Good.mkv"}})}},
		{"one file without a title", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.Dusk.1080p-Good.mkv"}, {Name: "Show.S01E02.1080p-Good.mkv"}})}},
		{"one revised episode", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.Dusk.1080p-Good.mkv"}, {Name: "Show.S01E02.Dawn.REPACK.1080p-Good.mkv"}})}},
		{"titled files with a hole", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.Dusk.1080p-Good.mkv"}, {Name: "Show.S01E03.Dawn.1080p-Good.mkv"}})}},
		{"other technical parts", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.Dusk.1080p-Good.mkv"}, {Name: "Show.S01E02.Dawn.720p-Good.mkv"}})}},
		{"bare numbers with a hole", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Show 01 [1080p].mkv"}, {Name: "[Good] Show 02 [1080p].mkv"}, {Name: "[Good] Show 04 [1080p].mkv"}})}},
		{"numbers of the names", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Area 51 [1080p].mkv"}, {Name: "[Good] Area 52 [1080p].mkv"}})}},
		{"bare numbers of two shows", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Show 01 [1080p].mkv"}, {Name: "[Good] Story 02 [1080p].mkv"}})}},
		{"bare number with a title", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "[Good] Show 01 Dusk [1080p].mkv"}, {Name: "[Good] Show 02 Dawn [1080p].mkv"}})}},
		{"titled sibling with a hole", ambiguousBatchUnqualified, []Release{mainRun, batchRelease("b", "Good", true, []File{{Name: "Show.S01E01.Dusk.1080p.BluRay-Good.mkv"}, {Name: "Show.S01E03.Dawn.1080p.BluRay-Good.mkv"}})}},
		{"extra like another release's episode", ambiguousBatchUnqualified, []Release{
			batchRelease("a", "Good", true, batchFiles("[Good] Show Menu - %02d [1080p].mkv", 1, 3, 1)),
			batchRelease("b", "Good", true, append(batchFiles("[Good] Show - %02d [1080p].mkv", 1, 3, 1), File{Name: "[Good] Show Menu - 01 [1080p].mkv", Size: 9})),
		}},
		{"two seasons", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, append(batchFiles(named, 1, 2, 1), batchFiles("Show.S02E%02d.1080p.BluRay-Good.mkv", 1, 2, 1)...))}},
		{"no edge group", skippedBatchTemplate, []Release{batchRelease("a", "Other", true, batchFiles(named, 1, 3, 1))}},
		{"non-ASCII", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, batchFiles("[Good] 星 Show - %02d (1080p).mkv", 1, 3, 1))}},
		{"gap", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, append(batchFiles(named, 1, 2, 1), batchFiles(named, 4, 4, 1)...))}},
		{"later half", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, batchFiles(named, 13, 24, 1))}},
		{"specials", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, batchFiles("Show.S00E%02d.1080p.BluRay-Good.mkv", 1, 3, 1))}},
		{"no technical token", skippedBatchTechnical, []Release{batchRelease("a", "Good", true, batchFiles("[Good] Show - %02d.mkv", 1, 3, 1))}},
		{"different files", ambiguousBatchIdentity, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", true, batchFiles(named, 1, 3, 2))}},
		{"unqualified sibling", ambiguousBatchUnqualified, []Release{mainRun, batchRelease("b", "Good", true, unnamed)}},
		{"single episode sibling", ambiguousBatchUnqualified, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", false, batchFiles(named, 4, 4, 1))}},
		{"strict key", ambiguousBatchStrictSource, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", false, []File{{Name: "Show.S01.1080p.BluRay-Good.mkv", Size: 9}})}},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			tables, report := compileBatchFixture(t, test.releases...)
			want := 0
			if strings.HasPrefix(test.name, "extra like") {
				want = 1 // the release the extra came with
			}
			if len(tables.Batch) != want {
				t.Fatalf("unexpected batch keys: %#v", tables.Batch)
			}
			if !batchReasons(report)[test.reason] {
				t.Fatalf("missing reason %q: %#v", test.reason, batchReasons(report))
			}
		})
	}
}

func TestBatchKeysSetExtrasAside(t *testing.T) {
	run := batchFiles("[Good] Show - S01E%02d (BD 1080p).mkv", 1, 3, 1)
	packed := run
	for _, name := range []string{
		"[Good] Show - NCOP (BD 1080p).mkv", "[Good] Show - NCED2v2 - Song (BD 1080p).mkv", "[Good] Show - S01NCOP01a (BD 1080p).mkv",
		"[Good] Other Name (Creditless ED1) [BD 1080p].mkv", "[Good] Show OP1 [BD 1080p].mkv", "[Good] Show - ED 2 [BD 1080p].mkv",
		"[Good] Show - Menu - 01 (BD 1080p).mkv", "[Good] Show Preview 02 [BD 1080p].mkv", "[Good] Show - PV1 [BD 1080p].mkv",
		"[Good] Show - CM02 [BD 1080p].mkv", "[Good] Show - SP01 [BD 1080p].mkv", "[Good] Show - S00E01 - Holiday (BD 720p).mkv",
		"[Good] Show - S01E03 - NCED (BD 1080p).mkv", "NCED.mkv",
	} {
		packed = append(packed[:len(packed):len(packed)], File{Name: name, Size: 7})
	}
	const key = "good|show|s1|1080p bd"
	// The same episodes with and without extras are one recommendation.
	tables, report := compileBatchFixture(t, batchRelease("a", "Good", true, packed), batchRelease("b", "Good", true, run))
	if len(tables.Batch) != 1 || tables.Batch[key] != 400 {
		t.Fatalf("batch keys = %#v %#v", tables.Batch, batchReasons(report))
	}
	// A show can be named like an extra.
	tables, _ = compileBatchFixture(t, batchRelease("a", "Good", true, batchFiles("[Good] Show SP - %02d (1080p).mkv", 1, 3, 1)))
	if tables.Batch["good|showsp|1-3|1080p"] != 400 {
		t.Fatalf("batch keys = %#v", tables.Batch)
	}
}

func TestBatchKeysReadPastEpisodeTitles(t *testing.T) {
	for _, test := range []struct {
		name, key string
		files     []string
	}{
		{"season", "good|show|s1|1080p bluray", []string{"Show.S01E01.The.Title.1080p.BluRay-Good.mkv", "Show.S01E02.Area.51.1080p.BluRay-Good.mkv"}},
		{"dash", "good|show|1-2|1080p bd", []string{"[Good] Show - 01 - Dusk (BD 1080p).mkv", "[Good] Show - 02 - Dawn, Again (BD 1080p) [ABCDEF12].mkv"}},
		{"split source", "good|show|s1|1080p blu ray", []string{"Show.S01E01.Dusk.Blu-ray.1080p-Good.mkv", "Show.S01E02.Dawn.Blu-ray.1080p-Good.mkv"}},
		{"versions", "good|show|1-2|1080p v2", []string{"[Good] Show - 01v2 - Dusk [1080p].mkv", "[Good] Show - 02v2 - Dawn [1080p].mkv"}},
		// A word every file repeats can describe the release.
		{"repeated word", "good|show|s1|1080p uncut", []string{"Show.S01E01.Dusk.Uncut.1080p-Good.mkv", "Show.S01E02.Dawn.Uncut.1080p-Good.mkv"}},
		{"repeated revision", "good|show|s1|1080p repack", []string{"Show.S01E01.Dusk.REPACK.1080p-Good.mkv", "Show.S01E02.Dawn.REPACK.1080p-Good.mkv"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			tables, report := compileSnapshotNames(t, test.files)
			if len(tables.Batch) != 1 || tables.Batch[test.key] != 400 {
				t.Fatalf("batch keys = %#v %#v", tables.Batch, batchReasons(report))
			}
		})
	}
}

func TestBatchKeysReadBareNumbers(t *testing.T) {
	for _, test := range []struct {
		name, key string
		files     []string
	}{
		{"spaces", "good|show|1-3|1080p bd", []string{"[Good] Show 01 [BD 1080p].mkv", "[Good] Show 02 [BD 1080p].mkv", "[Good] Show 03 [BD 1080p].mkv"}},
		{"dots", "good|show|1-2|1080p dvd", []string{"Show.01.1080p.DVD-Good.mkv", "Show.02.1080p.DVD-Good.mkv"}},
		{"show named with a number", "good|area51|1-2|1080p", []string{"[Good] Area 51 01 [1080p].mkv", "[Good] Area 51 02 [1080p].mkv"}},
		{"extras", "good|show|1-2|1080p", []string{"[Good] Show 01 [1080p].mkv", "[Good] Show 02 [1080p].mkv", "[Good] Show NCOP [1080p].mkv"}},
		{"dash wins over the name's number", "good|area51|1-2|1080p", []string{"[Good] Area 51 - 01 [1080p].mkv", "[Good] Area 51 - 02 [1080p].mkv"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			tables, report := compileSnapshotNames(t, test.files)
			if len(tables.Batch) != 1 || tables.Batch[test.key] != 400 {
				t.Fatalf("batch keys = %#v %#v", tables.Batch, batchReasons(report))
			}
		})
	}
}

func compileSnapshotNames(t *testing.T, names []string) (Tables, MatchReport) {
	t.Helper()
	files := []File{}
	for _, name := range names {
		files = append(files, File{Name: name, Size: 1})
	}
	return compileBatchFixture(t, batchRelease("a", "Good", true, files))
}

func TestInfoHashesAwardTheLowerLevel(t *testing.T) {
	agreed, split := strings.Repeat("a", 40), strings.Repeat("b", 40)
	release := func(id, hash string, best bool) Release {
		result := batchRelease(id, "Good", best, []File{})
		result.InfoHash = hash
		return result
	}
	tables, report := compileBatchFixture(t, release("a", agreed, true), release("b", agreed, true),
		release("c", split, true), release("d", split, false), release("e", "", true))
	if len(tables.InfoHash) != 2 || tables.InfoHash[agreed] != 400 || tables.InfoHash[split] != 200 {
		t.Fatalf("info hash table = %#v", tables.InfoHash)
	}
	if len(report.Ambiguous) != 0 || len(report.LowerLevel) != 1 || report.LowerLevel[0].Key != split || report.Provenance.InfoHashKeys != 2 {
		t.Fatalf("the lower level was not reported: %#v", report)
	}
	policy, stats, err := renderEncodedPolicy(tables)
	if err != nil || stats.SourceBytes != len(policy) {
		t.Fatal("info hash table did not render", err)
	}
	if !strings.Contains(policy, "\nB"+agreed+"\n") || !strings.Contains(policy, "\nL"+split+"\n") {
		t.Fatal("info hash records are missing from the policy")
	}
}

func TestInfoHashNormalizationFromTheAPI(t *testing.T) {
	valid := strings.Repeat("ABCDEF1234", 4)
	for _, test := range []struct {
		name, want string
		value      any
		invalid    bool
	}{
		{"uppercase", strings.ToLower(valid), valid, false},
		{"withheld", "", "<redacted>", false},
		{"empty", "", "", false},
		{"null", "", nil, false},
		{"short", "", "abcd", false},
		{"wrong type", "", 42, true},
	} {
		t.Run(test.name, func(t *testing.T) {
			entry := rawFixture("entry-a", "release-a")
			entry["expand"].(map[string]any)["trs"].([]any)[0].(map[string]any)["infoHash"] = test.value
			data, err := json.Marshal(map[string]any{"items": []any{entry}})
			if err != nil {
				t.Fatal(err)
			}
			snapshot, err := normalizeSnapshot(data)
			if test.invalid {
				if err == nil {
					t.Fatal("a non-string info hash was accepted")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if got := snapshot.Entries[0].Releases[0].InfoHash; got != test.want {
				t.Fatalf("info hash = %q, want %q", got, test.want)
			}
			normalized, err := json.Marshal(snapshot)
			if err != nil {
				t.Fatal(err)
			}
			if strings.Contains(string(normalized), "info_hash") != (test.want != "") {
				t.Fatal("an absent info hash must leave the normalized form unchanged")
			}
			if _, err := normalizeSnapshot(normalized); err != nil {
				t.Fatal(err)
			}
		})
	}
	broken := normalizedFixture(t)
	broken.Entries[0].Releases[0].InfoHash = strings.ToUpper(valid)
	data, err := json.Marshal(broken)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := normalizeSnapshot(data); err == nil {
		t.Fatal("a normalized snapshot must hold lowercase hex")
	}
}

const listingProperties = "[Blu-ray][MKV][h265 10-bit][1080p][FLAC 2.0][Dual Audio][Softsubs (Kite)]"

func listingRelease(id, group string, best bool, tracker Tracker, files []File) Release {
	release := batchRelease(id, group, best, files)
	release.Tracker = tracker
	return release
}

func listingScore(tables Tables, title string) int {
	score := 0
	for _, key := range listingKeys(title) {
		score = max(score, tables.TrackerListing[key])
	}
	return score
}

func TestTrackerListingsGiveOneKeyPerRelease(t *testing.T) {
	const files = "[Kite] Harbor Lantern - S01E%02d (BD 1080p HEVC FLAC).mkv"
	// The same files on a public tracker are the same release.
	tables, report := compileBatchFixture(t,
		listingRelease("a", "Kite", true, trackerAnimeBytes, batchFiles(files, 1, 3, 1)),
		listingRelease("b", "Kite", true, "nyaa", batchFiles(files, 1, 3, 1)),
	)
	if len(tables.TrackerListing) != 1 || tables.TrackerListing["kite|harborlantern|s1|bd|1080p|h265|"] != 400 {
		t.Fatalf("tracker listing keys = %#v", tables.TrackerListing)
	}
	if report.Provenance.TrackerListingKeys != 1 {
		t.Fatalf("tracker listing keys were not counted: %#v", report.Provenance)
	}
	if got := listingScore(tables, "[Kite] Harbor Lantern S01 "+listingProperties); got != 400 {
		t.Fatalf("score = %d", got)
	}
	policy, _, err := renderEncodedPolicy(tables)
	if err != nil || !strings.Contains(policy, "\nBkite|harborlantern|s1|bd|1080p|h265|\n") {
		t.Fatal("the tracker listing key is missing from the policy", err)
	}

	hashed := listingRelease("a", "Kite", true, trackerAnimeBytes, batchFiles(files, 1, 3, 1))
	hashed.InfoHash = strings.Repeat("a", 40)
	for _, release := range []Release{
		hashed,
		listingRelease("a", "Kite", true, "nyaa", batchFiles(files, 1, 3, 1)),
		listingRelease("a", "Kite", true, "", batchFiles(files, 1, 3, 1)),
	} {
		if tables, _ := compileBatchFixture(t, release); len(tables.TrackerListing) != 0 {
			t.Errorf("unexpected keys for tracker %q: %#v", release.Tracker, tables.TrackerListing)
		}
	}
}

func TestTrackerListingKeepsOnlyFactsTheFilesState(t *testing.T) {
	tables, _ := compileBatchFixture(t, listingRelease("a", "Kite", false, trackerAnimeBytes, batchFiles("[Kite] Harbor Lantern 2nd Season - %02d (1080p).mkv", 1, 3, 1)))
	if tables.TrackerListing["kite|harborlantern|s2||1080p||"] != 200 {
		t.Fatalf("tracker listing keys = %#v", tables.TrackerListing)
	}
	for title, want := range map[string]int{
		"[Kite] Harbor Lantern S02 " + listingProperties:            200,
		"[Kite] Harbor Lantern 2nd Season S02 " + listingProperties: 200,
		"[Kite] Harbor Lantern S01 " + listingProperties:            0,
		"[Kite] Harbor Lantern 2nd Season S01 " + listingProperties: 0,
		"[Kite] Harbor Lantern S00 S02 " + listingProperties:        0,
		"[Kite] Harbor Lantern S02 [Blu-ray][Softsubs (Kite)]":      0,
	} {
		if got := listingScore(tables, title); got != want {
			t.Errorf("score(%q) = %d, want %d", title, got, want)
		}
	}
}

func TestTrackerListingsRefuseUncertainEvidence(t *testing.T) {
	const named = "[Kite] Harbor Lantern - S01E%02d (BD 1080p HEVC).mkv"
	listed := listingRelease("a", "Kite", true, trackerAnimeBytes, batchFiles(named, 1, 3, 1))
	files := func(template string) []File { return batchFiles(template, 1, 3, 2) }
	for _, test := range []struct {
		name, reason string
		releases     []Release
	}{
		{"different files", ambiguousListingIdentity, []Release{listed, listingRelease("b", "Kite", true, "nyaa", files(named))}},
		{"dropped audio", ambiguousListingIdentity, []Release{listed, listingRelease("b", "Kite", true, "nyaa", files("[Kite] Harbor Lantern - S01E%02d (BD 1080p HEVC Opus).mkv"))}},
		{"unstated fact", ambiguousListingIdentity, []Release{listed, listingRelease("b", "Kite", true, "nyaa", files("[Kite] Harbor Lantern - %02d (1080p).mkv"))}},
		{"no file template", ambiguousListingIdentity, []Release{listed, listingRelease("b", "Kite", true, "nyaa", []File{{Name: "Harbor.Lantern.S01E01.Dawn.1080p.BluRay-Kite.mkv"}, {Name: "Harbor.Lantern.S01E02.Dusk.1080p.BluRay-Kite.mkv"}})}},
		{"whole season file", ambiguousListingIdentity, []Release{listed, listingRelease("b", "Kite", true, "nyaa", []File{{Name: "Harbor.Lantern.S01.1080p.BluRay-Kite.mkv"}})}},
		{"later season", ambiguousListingSeason, []Release{listed, listingRelease("b", "Kite", true, "nyaa", files("[Kite] Harbor Lantern - S02E%02d (BD 1080p HEVC).mkv"))}},
		{"specials", ambiguousListingSeason, []Release{listed, listingRelease("b", "Kite", true, "nyaa", files("[Kite] Harbor Lantern - S00E%02d (BD 1080p HEVC).mkv"))}},
		{"later half", skippedListingSeason, []Release{listingRelease("a", "Kite", true, trackerAnimeBytes, batchFiles("[Kite] Harbor Lantern - %02d (1080p).mkv", 13, 24, 1))}},
		{"two seasons named", skippedListingSeason, []Release{listingRelease("a", "Kite", true, trackerAnimeBytes, files("[Kite] Harbor Lantern 2nd Season - S01E%02d (1080p).mkv"))}},
		{"codec only", skippedListingFacts, []Release{listingRelease("a", "Kite", true, trackerAnimeBytes, files("[Kite] Harbor Lantern - %02d (HEVC).mkv"))}},
		{"two sources", skippedListingConflicts, []Release{listingRelease("a", "Kite", true, trackerAnimeBytes, files("[Kite] Harbor Lantern - %02d (BD WEB 1080p).mkv"))}},
	} {
		t.Run(test.name, func(t *testing.T) {
			tables, report := compileBatchFixture(t, test.releases...)
			if len(tables.TrackerListing) != 0 {
				t.Fatalf("unexpected keys: %#v", tables.TrackerListing)
			}
			if !batchReasons(report)[test.reason] {
				t.Fatalf("missing reason %q: %#v", test.reason, batchReasons(report))
			}
		})
	}

	// A release whose stated facts differ cannot be the listed one.
	tables, _ := compileBatchFixture(t, listed, listingRelease("b", "Kite", false, "nyaa", files("[Kite] Harbor Lantern - S01E%02d (WEB 720p AVC).mkv")))
	if len(tables.TrackerListing) != 1 {
		t.Fatalf("a distinct release removed the key: %#v", tables.TrackerListing)
	}

	alias := map[string]Override{"b": {Aliases: []string{"[Kite] Harbor Lantern S01 " + listingProperties}}}
	tables, report, err := compileSnapshot(matcherSnapshot(listed, batchRelease("b", "Kite", false, []File{})), Overrides{Releases: alias})
	if err != nil || len(tables.TrackerListing) != 0 || !batchReasons(report)[ambiguousListingStrict] {
		t.Fatalf("an alias at another level kept the key: %#v %v", tables.TrackerListing, err)
	}
}

// The policy cannot run here. This holds its expressions and tables equal to
// the Go ones; the engine corpus runs the same cases through the policy.
func TestTrackerListingPolicyMatchesTheGenerator(t *testing.T) {
	for _, pattern := range []string{
		listingTitle.String(), listingCredit.String(), listingParenthetical.String(), listingSeasonSuffix.String(),
		listingSeasonOrdinal.String(), listingScanlines.String(), listingFrameSize.String(),
	} {
		if !strings.Contains(policyTemplate, "`"+pattern+"`") {
			t.Errorf("policy.rego does not use %s", pattern)
		}
	}
	for _, spelling := range listingSpellings {
		if !strings.Contains(policyTemplate, fmt.Sprintf("%q, %q)", spelling[0], spelling[1])) {
			t.Errorf("policy.rego does not rewrite %q", spelling[0])
		}
	}
	for name, table := range map[string]map[string]string{
		"listing_sources": listingSources, "listing_codecs": listingCodecs, "listing_frame_widths": listingFrameWidths,
	} {
		_, source, found := strings.Cut(policyTemplate, "\n"+name+" := ")
		var got map[string]string
		if !found || json.NewDecoder(strings.NewReader(source)).Decode(&got) != nil || !maps.Equal(got, table) {
			t.Errorf("%s differs: %#v", name, got)
		}
	}

	snapshot, err := loadSnapshot("fixtures/snapshot.json")
	if err != nil {
		t.Fatal(err)
	}
	tables, _, err := compileSnapshot(snapshot, Overrides{Releases: map[string]Override{}})
	if err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile("fixtures/cases.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct {
		Title     string `json:"title"`
		Code      string `json:"code"`
		Score     int    `json:"score"`
		InfoHash  string `json:"info_hash"`
		IsAnime   *bool  `json:"is_anime"`
		TorrentID string `json:"tracker_torrent_id"`
		Size      int64  `json:"size_bytes"`
	}
	if err := json.Unmarshal(data, &cases); err != nil {
		t.Fatal(err)
	}
	matched := 0
	for _, item := range cases {
		if item.InfoHash != "" || item.TorrentID != "" || item.Size != 0 || item.IsAnime != nil {
			continue
		}
		want := 0
		if strings.HasPrefix(item.Code, "seadex_tracker_listing_") {
			matched++
			want = item.Score
		}
		if got := listingScore(tables, item.Title); got != want {
			t.Errorf("score(%q) = %d, want %d", item.Title, got, want)
		}
	}
	if matched < 8 {
		t.Fatalf("only %d tracker listing cases", matched)
	}
}

func TestTrackerNormalizationFromTheAPI(t *testing.T) {
	for _, test := range []struct {
		name    string
		value   any
		want    Tracker
		invalid bool
	}{
		{"AnimeBytes", "AB", trackerAnimeBytes, false},
		{"other", " Nyaa ", "nyaa", false},
		{"null", nil, "", false},
		{"wrong type", 42, "", true},
	} {
		t.Run(test.name, func(t *testing.T) {
			entry := rawFixture("entry-a", "release-a")
			entry["expand"].(map[string]any)["trs"].([]any)[0].(map[string]any)["tracker"] = test.value
			data, err := json.Marshal(map[string]any{"items": []any{entry}})
			if err != nil {
				t.Fatal(err)
			}
			snapshot, err := normalizeSnapshot(data)
			if (err != nil) != test.invalid {
				t.Fatalf("error = %v", err)
			}
			if test.invalid {
				return
			}
			if got := snapshot.Entries[0].Releases[0].Tracker; got != test.want {
				t.Fatalf("tracker = %q, want %q", got, test.want)
			}
			normalized, err := json.Marshal(snapshot)
			if err != nil {
				t.Fatal(err)
			}
			if strings.Contains(string(normalized), `"tracker"`) != (test.want != "") {
				t.Fatal("an absent tracker must leave the normalized form unchanged")
			}
			if _, err := normalizeSnapshot(normalized); err != nil {
				t.Fatal(err)
			}
		})
	}
}
