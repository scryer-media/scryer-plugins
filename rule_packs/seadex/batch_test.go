package main

import (
	"encoding/json"
	"fmt"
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
		if item.Kind == "batch" || item.Kind == "info_hash" {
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
	extra := append(batchFiles(named, 1, 3, 1), File{Name: "Show.S01.NCED.1080p.BluRay-Good.mkv", Size: 1})
	tests := []struct {
		name, reason string
		releases     []Release
	}{
		{"episode titles", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, []File{{Name: "Show.S01E01.One.1080p-Good.mkv"}, {Name: "Show.S01E02.Two.1080p-Good.mkv"}})}},
		{"extra video", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, extra)}},
		{"two seasons", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, append(batchFiles(named, 1, 2, 1), batchFiles("Show.S02E%02d.1080p.BluRay-Good.mkv", 1, 2, 1)...))}},
		{"no edge group", skippedBatchTemplate, []Release{batchRelease("a", "Other", true, batchFiles(named, 1, 3, 1))}},
		{"non-ASCII", skippedBatchTemplate, []Release{batchRelease("a", "Good", true, batchFiles("[Good] 星 Show - %02d (1080p).mkv", 1, 3, 1))}},
		{"gap", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, append(batchFiles(named, 1, 2, 1), batchFiles(named, 4, 4, 1)...))}},
		{"later half", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, batchFiles(named, 13, 24, 1))}},
		{"specials", skippedBatchEpisodes, []Release{batchRelease("a", "Good", true, batchFiles("Show.S00E%02d.1080p.BluRay-Good.mkv", 1, 3, 1))}},
		{"no technical token", skippedBatchTechnical, []Release{batchRelease("a", "Good", true, batchFiles("[Good] Show - %02d.mkv", 1, 3, 1))}},
		{"different levels", ambiguousBatchIdentity, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", false, batchFiles(named, 1, 3, 1))}},
		{"different files", ambiguousBatchIdentity, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", true, batchFiles(named, 1, 3, 2))}},
		{"unqualified sibling", ambiguousBatchUnqualified, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", true, extra)}},
		{"single episode sibling", ambiguousBatchUnqualified, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", false, batchFiles(named, 4, 4, 1))}},
		{"strict key", ambiguousBatchStrictSource, []Release{batchRelease("a", "Good", true, batchFiles(named, 1, 3, 1)), batchRelease("b", "Good", false, []File{{Name: "Show.S01.1080p.BluRay-Good.mkv", Size: 9}})}},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			tables, report := compileBatchFixture(t, test.releases...)
			if len(tables.Batch) != 0 {
				t.Fatalf("unexpected batch keys: %#v", tables.Batch)
			}
			if !batchReasons(report)[test.reason] {
				t.Fatalf("missing reason %q: %#v", test.reason, batchReasons(report))
			}
		})
	}
}

func TestInfoHashesKeepAgreementAndReportConflicts(t *testing.T) {
	agreed, conflicting := strings.Repeat("a", 40), strings.Repeat("b", 40)
	release := func(id, hash string, best bool) Release {
		result := batchRelease(id, "Good", best, []File{})
		result.InfoHash = hash
		return result
	}
	tables, report := compileBatchFixture(t, release("a", agreed, true), release("b", agreed, true),
		release("c", conflicting, true), release("d", conflicting, false), release("e", "", true))
	if len(tables.InfoHash) != 1 || tables.InfoHash[agreed] != 400 || !tables.InfoHashCollisions[conflicting] {
		t.Fatalf("info hash tables = %#v %#v", tables.InfoHash, tables.InfoHashCollisions)
	}
	if !batchReasons(report)[ambiguousInfoHash] || report.Provenance.InfoHashKeys != 1 {
		t.Fatalf("conflict was not reported: %#v", report)
	}
	policy, stats, err := renderEncodedPolicy(tables)
	if err != nil || stats.SourceBytes != len(policy) {
		t.Fatal("info hash table did not render", err)
	}
	if !strings.Contains(policy, "\nB"+agreed+"\n") || !strings.Contains(policy, "\nX"+conflicting+"\n") {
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
