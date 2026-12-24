package main

import (
	"encoding/json"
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
	strictRoute := "B\t" + strictSkeleton
	record := table.routes[bucketIdentifier(strictRoute)][strictRoute].([]any)
	constants := record[0].([]string)
	if got, want := strings.Join(constants, ","), ",,,1080,264"; got != want {
		t.Fatalf("dense constants = %q, want %q", got, want)
	}
	chunks := record[1].([]string)
	joined := strings.Join(chunks, "")
	for _, expected := range []string{"\n01,02,1\n", "\n02,01,2\n"} {
		if !strings.Contains(joined, expected) {
			t.Fatalf("missing correlated tuple %q in %q", expected, joined)
		}
	}
	if strings.Contains(joined, "\n01,01,2\n") {
		t.Fatalf("cross-product tuple was emitted: %q", joined)
	}

	listedSkeleton, _ := encodedTemplateKey("listed s01e02 v1 1080p x264")
	if _, exists := table.routes[bucketIdentifier("L\t"+listedSkeleton)]["L\t"+listedSkeleton]; !exists {
		t.Fatal("listed route missing or merged with best route")
	}
	blockedSkeleton, _ := encodedTemplateKey("blocked s01e02 v1 1080p x264")
	if _, exists := table.routes[bucketIdentifier("X\t"+blockedSkeleton)]["X\t"+blockedSkeleton]; !exists {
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
	for bucket, payload := range renderedBuckets(t, policy, table+"_frames") {
		var heads map[string][][3]json.RawMessage
		if err := json.Unmarshal([]byte(payload), &heads); err != nil {
			t.Fatal(err)
		}
		for head, frames := range heads {
			if bucketIdentifier(head) != bucket {
				t.Fatalf("frame head %q is in bucket %s", head, bucket)
			}
			for _, frame := range frames {
				var code, suffix string
				var chunks []string
				for index, target := range []any{&code, &suffix, &chunks} {
					if err := json.Unmarshal(frame[index], target); err != nil {
						t.Fatal(err)
					}
				}
				for _, chunk := range chunks {
					for _, rest := range strings.Split(chunk[1:len(chunk)-1], "\n") {
						key := head + unblobKey(rest) + suffix
						if encodedFrameHead.FindString(key) != head {
							t.Fatalf("%q does not lead to frame head %q", key, head)
						}
						add(key, code[0])
					}
				}
			}
		}
	}
	for bucket, payload := range renderedBuckets(t, policy, table+"_template_routes") {
		var routes map[string][2][]string
		if err := json.Unmarshal([]byte(payload), &routes); err != nil {
			t.Fatal(err)
		}
		for route, record := range routes {
			if bucketIdentifier(route) != bucket {
				t.Fatalf("template %q is in bucket %s", route, bucket)
			}
			for _, chunk := range record[1] {
				for _, tuple := range strings.Split(chunk[1:len(chunk)-1], "\n") {
					variables := strings.Split(tuple, ",")
					captures := append([]string(nil), record[0]...)
					for index, constant := range captures {
						if constant == "" {
							captures[index], variables = variables[0], variables[1:]
						}
					}
					key, err := restoreEncodedTemplate(route[2:], captures)
					if err != nil {
						t.Fatal(err)
					}
					if skeleton, _ := encodedTemplateKey(key); skeleton != route[2:] {
						t.Fatalf("%q does not lead to template %q", key, route)
					}
					add(key, route[0])
				}
			}
		}
	}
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
	short, _, err := encodeTable(map[string]int{"a s01e01 x b": 400, "a s01e02 y c": 400})
	if err != nil {
		t.Fatal(err)
	}
	if len(short.frames) != 0 || len(short.direct) == 0 {
		t.Fatalf("short names use frames: %#v", short)
	}
}
