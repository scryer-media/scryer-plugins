package main

import (
	"maps"
	"strconv"
	"strings"
	"testing"
)

func TestEncodedTemplateCodecRoundTripsReservedMarkers(t *testing.T) {
	keys := []string{
		"show ¦ § 42",
		"show ¦¦§ 42",
		"show §¦ 42",
		"show ` %\n\r 42",
	}
	representations := map[string]bool{}
	for _, key := range keys {
		skeleton, captures := encodedTemplateKey(key)
		restored, err := restoreEncodedTemplate(skeleton, captures)
		if err != nil {
			t.Fatal(err)
		}
		if restored != key {
			t.Fatalf("codec restored %q, want %q", restored, key)
		}
		representation := skeleton + "\x00" + strings.Join(captures, ",")
		if representations[representation] {
			t.Fatalf("codec collision for %q", key)
		}
		representations[representation] = true
	}
	if got, want := blobKey("`%\n\r"), "%60%25%0A%0D"; got != want {
		t.Fatalf("blob key = %q, want %q", got, want)
	}
}

func TestEncodedRoutesKeepCorrelatedTuplesAndScoresSeparate(t *testing.T) {
	values := map[string]int{
		"show s01e02 v1 1080p x264":   400,
		"show s02e01 v2 1080p x264":   400,
		"listed s01e02 v1 1080p x264": 200,
		"listed s02e01 v2 1080p x264": 200,
	}
	table, _, err := encodeTable(values, map[string]int{
		"blocked s01e02 v1 1080p x264": 1,
		"blocked s02e01 v2 1080p x264": 1,
	})
	if err != nil {
		t.Fatal(err)
	}

	strictSkeleton, _ := encodedTemplateKey("show s01e02 v1 1080p x264")
	records := table.routes[bucketIdentifier(strictSkeleton)][strictSkeleton]
	if len(records) != 1 || records[0].code != 'B' {
		t.Fatalf("unexpected template records: %#v", records)
	}
	if got, want := records[0].common, ",,,1080,264"; got != want {
		t.Fatalf("dense constants = %q, want %q", got, want)
	}
	joined := records[0].values
	for _, expected := range []string{" 01,02,1 ", " 02,01,2 "} {
		if !strings.Contains(joined, expected) {
			t.Fatalf("missing correlated tuple %q in %q", expected, joined)
		}
	}
	if strings.Contains(joined, " 01,01,2 ") {
		t.Fatalf("cross-product tuple was emitted: %q", joined)
	}

	listedSkeleton, _ := encodedTemplateKey("listed s01e02 v1 1080p x264")
	if records := table.routes[bucketIdentifier(listedSkeleton)][listedSkeleton]; len(records) != 1 || records[0].code != 'L' {
		t.Fatal("listed route missing or merged with best route")
	}
	blockedSkeleton, _ := encodedTemplateKey("blocked s01e02 v1 1080p x264")
	if records := table.routes[bucketIdentifier(blockedSkeleton)][blockedSkeleton]; len(records) != 1 || records[0].code != 'X' {
		t.Fatal("strict collision route missing")
	}
}

func TestEncodedRendererHasBoundedLinesAndPhysicalStats(t *testing.T) {
	tables := Tables{
		Strict: map[string]int{
			"show s01e02 v1 1080p x264": 400,
			"show s02e01 v2 1080p x264": 400,
			"literal ` % 03":            200,
		},
		StrictCollisions: map[string]bool{"blocked s01e02 v1 1080p x264": true},
		Tolerant: map[string]int{
			"group|show s01e02 v1 1080p x264": 400,
			"group|show s02e01 v2 1080p x264": 400,
		},
		TolerantCollisions: map[string]bool{},
	}
	policy, stats, err := renderEncodedPolicy(tables)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(policy, "__STRICT_DIRECT__") || strings.Contains(policy, "__TOLERANT_ROUTES__") {
		t.Fatal("unrendered policy placeholder")
	}
	if !strings.Contains(policy, "default selected_match := []") {
		t.Fatal("cached selected match rule missing")
	}
	if stats.DirectBuckets.KeyCount != stats.DirectEntries || stats.TemplateBuckets.KeyCount == 0 {
		t.Fatalf("unexpected index statistics: %#v", stats)
	}
	if stats.SourceBytes != len(policy) || stats.SourceLines != strings.Count(policy, "\n")+1 {
		t.Fatalf("source statistics do not describe rendered policy: %#v", stats)
	}
	for _, line := range strings.Split(policy, "\n") {
		if len(line) > 1024 {
			t.Fatalf("rendered line exceeds limit: %d bytes", len(line))
		}
	}
}

// renderedBuckets reads one table back from the rendered policy text.
func renderedBuckets(t *testing.T, policy, name string) map[string]string {
	t.Helper()
	_, text, found := strings.Cut(policy, "\n"+name+" := {")
	if !found {
		t.Fatalf("policy has no %s table", name)
	}
	buckets := map[string]string{}
	for !strings.HasPrefix(strings.TrimSpace(text), "}") {
		header, rest, opened := strings.Cut(text, ": `")
		content, after, closed := strings.Cut(rest, "`,")
		bucket, err := strconv.Unquote(strings.TrimSpace(header))
		if !opened || !closed || err != nil {
			t.Fatalf("%s: malformed bucket near %.80q", name, text)
		}
		buckets[bucket] = content
		text = after
	}
	return buckets
}

func unblobKey(value string) string {
	return strings.NewReplacer("%0D", "\r", "%0A", "\n", "%60", "`", "%25", "%").Replace(value)
}

// decodeRenderedNames restores every stored name and its code. It also checks
// that each name leads to the bucket and route that hold it, because the policy
// finds a record only from the candidate's own text.
func decodeRenderedNames(t *testing.T, policy, table string) map[string]byte {
	t.Helper()
	names := map[string]byte{}
	add := func(key string, code byte) {
		if _, exists := names[key]; exists {
			t.Fatalf("%s stores %q twice", table, key)
		}
		names[key] = code
	}
	for bucket, blob := range renderedBuckets(t, policy, table+"_direct_buckets") {
		for _, record := range strings.Split(strings.Trim(blob, "\n"), "\n\n") {
			key := unblobKey(record[1:])
			if bucketIdentifier(key) != bucket {
				t.Fatalf("%q is in direct bucket %s", key, bucket)
			}
			add(key, record[0])
		}
	}
	shared := func(name string, restore func(route, common, value string) string) {
		for bucket, blob := range renderedBuckets(t, policy, table+name) {
			routes := map[string]bool{}
			for _, record := range strings.Split(blob, "\t\n\t=")[1:] {
				fields := strings.Split(record, "\t")
				route := unblobKey(fields[0])
				if bucketIdentifier(route) != bucket || routes[route] {
					t.Fatalf("route %q is repeated or misplaced in bucket %s", route, bucket)
				}
				routes[route] = true
				for index := 1; index < len(fields); index += 2 {
					code, common, values := fields[index][0], fields[index][1:], fields[index+1]
					separator := values[:1]
					values = strings.ReplaceAll(values, " \n ", " ")
					for _, value := range strings.Split(values[1:len(values)-1], separator) {
						add(restore(route, common, value), code)
					}
				}
			}
		}
	}
	shared("_frames", func(head, suffix, rest string) string {
		key := head + unblobKey(rest+suffix)
		if encodedFrameHead.FindString(key) != head {
			t.Fatalf("%q does not lead to frame head %q", key, head)
		}
		return key
	})
	shared("_template_routes", func(skeleton, constants, tuple string) string {
		variables := strings.Split(tuple, ",")
		captures := strings.Split(constants, ",")
		for index, constant := range captures {
			if constant == "" {
				captures[index], variables = variables[0], variables[1:]
			}
		}
		key, err := restoreEncodedTemplate(skeleton, captures)
		if err != nil || len(variables) != 0 {
			t.Fatalf("template %q: tuple %q does not fit: %v", skeleton, tuple, err)
		}
		if found, _ := encodedTemplateKey(key); found != skeleton {
			t.Fatalf("%q does not lead to template %q", key, skeleton)
		}
		return key
	})
	return names
}

func TestRenderedPolicyHoldsExactlyTheSnapshotNames(t *testing.T) {
	snapshot, err := loadSnapshot("snapshot.json.gz")
	if err != nil {
		t.Fatal(err)
	}
	tables, _, err := compileSnapshot(snapshot, Overrides{SchemaVersion: 1, Releases: map[string]Override{}})
	if err != nil {
		t.Fatal(err)
	}
	policy, stats, err := renderEncodedPolicy(tables)
	if err != nil {
		t.Fatal(err)
	}
	if stats.FrameGroups == 0 || stats.FrameEntries < 2*stats.FrameGroups {
		t.Fatalf("snapshot names do not use frames: %#v", stats)
	}
	codes := func(valueMaps ...map[string]int) map[string]byte {
		names := map[string]byte{}
		for _, values := range valueMaps {
			for key, value := range values {
				names[key] = scoreCode(value)
			}
		}
		return names
	}
	strict := codes(tables.Strict, collisionScores(tables.StrictCollisions))
	if len(strict) != len(tables.Strict)+len(tables.StrictCollisions) {
		t.Fatal("a strict name is both accepted and a collision")
	}
	if !maps.Equal(decodeRenderedNames(t, policy, "strict"), strict) {
		t.Fatal("rendered strict names differ from the compiled names")
	}
	if !maps.Equal(decodeRenderedNames(t, policy, "tolerant"), codes(tables.Tolerant)) {
		t.Fatal("rendered tolerant names differ from the compiled names")
	}
}

func TestFramesAreUsedOnlyWhereTheySaveBytes(t *testing.T) {
	short, _, err := encodeTable(map[string]int{"a - x": 400, "a - y": 400})
	if err != nil {
		t.Fatal(err)
	}
	if len(short.frames) != 0 || len(short.direct) == 0 {
		t.Fatalf("short names use frames: %#v", short)
	}
}

func TestNamesNeverReadAsPackageDeclarations(t *testing.T) {
	names := map[string]int{}
	for _, title := range []string{"package for you", "package from home", "package on ice"} {
		names["[slate] paper comet - "+title+" [1080p bluray remux flac]"] = 400
	}
	for _, title := range []string{"red door", "blue window", "green roof"} {
		names["package fixture - "+title+" [1080p bluray remux flac]"] = 400
	}
	policy, stats, err := renderEncodedPolicy(Tables{Strict: names})
	if err != nil {
		t.Fatal(err)
	}
	if stats.FrameEntries != 3 || stats.DirectEntries != 3 {
		t.Fatalf("unexpected storage: %#v", stats)
	}
	for _, line := range strings.Split(policy, "\n") {
		if isPackageLine(line) {
			t.Fatalf("policy line reads as a package declaration: %q", line)
		}
	}
	decoded := decodeRenderedNames(t, policy, "strict")
	for name := range names {
		if decoded[name] != 'B' {
			t.Fatalf("%q was not restored", name)
		}
	}
}
