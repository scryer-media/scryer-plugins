package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	templateEscape      = "¦"
	templatePlaceholder = "§"
	tupleChunkBytes     = 400
	jsonWrapColumn      = 500
)

var encodedNumericToken = regexp.MustCompile(`[0-9a-f]{8}|[0-9]+`)

// encodedFrameHead finds the start that a file name shares with the other files
// of its release: through the episode marker, else through the first " - ", else
// through the first digit after other text. The policy holds the same pattern,
// so a candidate's own text names its frames.
var encodedFrameHead = regexp.MustCompile(`^(?:.*?s[0-9]+e|.*? - |.*?[^0-9][0-9])`)

// EncodingStats describes the physical policy representation. It excludes
// report-only provenance and ambiguity details, which remain in MatchReport.
type EncodingStats struct {
	DirectBuckets   IndexStats `json:"direct_buckets"`
	DirectEntries   int        `json:"direct_entries"`
	FrameBuckets    IndexStats `json:"frame_buckets"`
	FrameEntries    int        `json:"frame_entries"`
	FrameGroups     int        `json:"frame_groups"`
	RouteBuckets    int        `json:"route_buckets"`
	SourceBytes     int        `json:"source_bytes"`
	SourceLines     int        `json:"source_lines"`
	TemplateBuckets IndexStats `json:"template_buckets"`
	TemplateGroups  int        `json:"template_groups"`
	TupleChunks     int        `json:"tuple_chunks"`
}

// IndexStats measures the concrete length-indexed maps evaluated by the
// policy. BucketCount is per rendered table, so strict and tolerant buckets
// with the same length remain separate runtime objects.
type IndexStats struct {
	BucketCount int     `json:"bucket_count"`
	KeyCount    int     `json:"key_count"`
	MaxKeys     int     `json:"max_keys"`
	MeanKeys    float64 `json:"mean_keys"`
}

type encodedGroup struct {
	captures [][]string
	code     byte
	skeleton string
	tuples   map[string]bool
}

// encodedName is a name that shares no numeric template with another name.
type encodedName struct {
	code byte
	key  string
}

// encodedFrame stores what its names have in common once. Each rest is a name's
// complete text between the head and the suffix, so its episode number and its
// title stay in one record.
type encodedFrame struct {
	code   byte
	rests  []string
	suffix string
}

type encodedTable struct {
	direct map[string]map[string]string
	frames map[string]map[string]any
	routes map[string]map[string]any
}

func renderEncodedPolicy(tables Tables) (string, EncodingStats, error) {
	strict, strictStats, err := encodeTable(tables.Strict, collisionScores(tables.StrictCollisions))
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerant, tolerantStats, err := encodeTable(tables.Tolerant)
	if err != nil {
		return "", EncodingStats{}, err
	}
	strictDirect, err := renderRawBuckets(strict.direct)
	if err != nil {
		return "", EncodingStats{}, err
	}
	strictFrames, err := renderRouteBuckets(strict.frames)
	if err != nil {
		return "", EncodingStats{}, err
	}
	strictRoutes, err := renderRouteBuckets(strict.routes)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantDirect, err := renderRawBuckets(tolerant.direct)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantFrames, err := renderRouteBuckets(tolerant.frames)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantRoutes, err := renderRouteBuckets(tolerant.routes)
	if err != nil {
		return "", EncodingStats{}, err
	}
	infoHashes := renderFramedBuckets(func(key string) string { return key[:1] }, tables.InfoHash)
	batches := renderFramedBuckets(bucketIdentifier, tables.Batch)
	listings := renderFramedBuckets(bucketIdentifier, tables.TrackerListing)
	policy := strings.NewReplacer(
		"__INFO_HASHES__", infoHashes,
		"__BATCHES__", batches,
		"__TRACKER_LISTINGS__", listings,
		"__STRICT_DIRECT__", strictDirect,
		"__STRICT_FRAMES__", strictFrames,
		"__STRICT_ROUTES__", strictRoutes,
		"__TOLERANT_DIRECT__", tolerantDirect,
		"__TOLERANT_FRAMES__", tolerantFrames,
		"__TOLERANT_ROUTES__", tolerantRoutes,
	).Replace(policyTemplate)
	stats := EncodingStats{
		DirectBuckets:   indexStats(strict.direct, tolerant.direct),
		DirectEntries:   strictStats.DirectEntries + tolerantStats.DirectEntries,
		FrameBuckets:    indexStats(strict.frames, tolerant.frames),
		FrameEntries:    strictStats.FrameEntries + tolerantStats.FrameEntries,
		FrameGroups:     strictStats.FrameGroups + tolerantStats.FrameGroups,
		RouteBuckets:    strictStats.RouteBuckets + tolerantStats.RouteBuckets,
		SourceBytes:     len(policy),
		SourceLines:     strings.Count(policy, "\n") + 1,
		TemplateBuckets: indexStats(strict.routes, tolerant.routes),
		TemplateGroups:  strictStats.TemplateGroups + tolerantStats.TemplateGroups,
		TupleChunks:     strictStats.TupleChunks + tolerantStats.TupleChunks,
	}
	return policy, stats, nil
}

func indexStats[V any](tables ...map[string]map[string]V) IndexStats {
	stats := IndexStats{}
	for _, table := range tables {
		for _, bucket := range table {
			stats.BucketCount++
			stats.KeyCount += len(bucket)
			if len(bucket) > stats.MaxKeys {
				stats.MaxKeys = len(bucket)
			}
		}
	}
	if stats.BucketCount > 0 {
		stats.MeanKeys = float64(stats.KeyCount) / float64(stats.BucketCount)
	}
	return stats
}

// encodingStats is intentionally separate from generation callers so coverage
// reporting can record physical policy characteristics without writing output.
func encodingStats(tables Tables) (EncodingStats, error) {
	_, stats, err := renderEncodedPolicy(tables)
	return stats, err
}

func encodeTable(valueMaps ...map[string]int) (encodedTable, EncodingStats, error) {
	groups := map[string]*encodedGroup{}
	for _, values := range valueMaps {
		for key, value := range values {
			code := scoreCode(value)
			skeleton, captures := encodedTemplateKey(key)
			tuple := strings.Join(captures, ",")
			groupKey := string(code) + "\x00" + skeleton
			group := groups[groupKey]
			if group == nil {
				group = &encodedGroup{code: code, skeleton: skeleton, tuples: map[string]bool{}}
				groups[groupKey] = group
			}
			if group.tuples[tuple] {
				return encodedTable{}, EncodingStats{}, fmt.Errorf("duplicate encoded tuple for %q", key)
			}
			group.tuples[tuple] = true
			group.captures = append(group.captures, captures)
		}
	}
	result := encodedTable{
		direct: map[string]map[string]string{},
		frames: map[string]map[string]any{},
		routes: map[string]map[string]any{},
	}
	stats := EncodingStats{}
	single := []encodedName{}
	groupKeys := sortedMapKeys(groups)
	for _, groupKey := range groupKeys {
		group := groups[groupKey]
		if len(group.tuples) == 1 {
			for tuple := range group.tuples {
				key, err := restoreEncodedTemplate(group.skeleton, tupleCaptures(tuple))
				if err != nil {
					return encodedTable{}, EncodingStats{}, err
				}
				single = append(single, encodedName{code: group.code, key: key})
			}
			continue
		}
		stats.TemplateGroups++
		constants, chunks, err := encodedGroupData(group)
		if err != nil {
			return encodedTable{}, EncodingStats{}, err
		}
		routeKey := string(group.code) + "\t" + group.skeleton
		bucket := bucketIdentifier(routeKey)
		if result.routes[bucket] == nil {
			result.routes[bucket] = map[string]any{}
		}
		result.routes[bucket][routeKey] = []any{constants, chunks}
		stats.TupleChunks += len(chunks)
	}
	stats.RouteBuckets = len(result.routes)
	frames, direct, err := frameNames(single)
	if err != nil {
		return encodedTable{}, EncodingStats{}, err
	}
	for head, group := range frames {
		bucket := bucketIdentifier(head)
		if result.frames[bucket] == nil {
			result.frames[bucket] = map[string]any{}
		}
		records := make([]any, 0, len(group))
		for _, frame := range group {
			records = append(records, frameRecord(frame))
			stats.FrameEntries += len(frame.rests)
			stats.FrameGroups++
		}
		result.frames[bucket][head] = records
	}
	for _, name := range direct {
		bucket := bucketIdentifier(name.key)
		if result.direct[bucket] == nil {
			result.direct[bucket] = map[string]string{}
		}
		result.direct[bucket][string(name.code)+name.key] = string(name.code) + blobKey(name.key)
		stats.DirectEntries++
	}
	return result, stats, nil
}

// frameNames puts names that share a head and an ending into frames, wherever
// that takes fewer policy bytes than a complete record for each name. It returns
// the frames by head and the names that stay complete.
func frameNames(names []encodedName) (map[string][]encodedFrame, []encodedName, error) {
	type headGroup map[byte][]string
	groups := map[string]headGroup{}
	direct := []encodedName{}
	for _, name := range names {
		head := encodedFrameHead.FindString(name.key)
		// A frame cannot split a long rest over policy lines.
		if head == "" || len(name.key) > tupleChunkBytes {
			direct = append(direct, name)
			continue
		}
		if groups[head] == nil {
			groups[head] = headGroup{}
		}
		groups[head][name.code] = append(groups[head][name.code], strings.TrimPrefix(name.key, head))
	}
	frames := map[string][]encodedFrame{}
	for _, head := range sortedMapKeys(groups) {
		headBytes, err := routeJSONBytes(head)
		if err != nil {
			return nil, nil, err
		}
		group := []encodedFrame{}
		framed, complete := headBytes+len(":[],"), 0
		left, all := []encodedName{}, []encodedName{}
		for _, code := range []byte{'B', 'L', 'X'} {
			rests := groups[head][code]
			if len(rests) == 0 {
				continue
			}
			split, err := splitFrames(head, code, rests)
			if err != nil {
				return nil, nil, err
			}
			framed += split.bytes
			group = append(group, split.frames...)
			for _, rest := range split.direct {
				left = append(left, encodedName{code: code, key: head + rest})
			}
			for _, rest := range rests {
				complete += directBytes(head + rest)
				all = append(all, encodedName{code: code, key: head + rest})
			}
		}
		if len(group) == 0 || framed >= complete {
			direct = append(direct, all...)
			continue
		}
		direct = append(direct, left...)
		frames[head] = group
	}
	return frames, direct, nil
}

type frameSplit struct {
	bytes  int
	direct []string
	frames []encodedFrame
}

// splitFrames compares one frame for all rests with separate frames for each
// longer ending, and returns the smaller form.
func splitFrames(head string, code byte, rests []string) (frameSplit, error) {
	complete := frameSplit{direct: rests}
	for _, rest := range rests {
		complete.bytes += directBytes(head + rest)
	}
	if len(rests) < 2 {
		return complete, nil
	}
	suffix := commonSuffix(rests)
	frame := encodedFrame{code: code, suffix: suffix}
	endings := map[rune][]string{}
	for _, rest := range rests {
		middle := strings.TrimSuffix(rest, suffix)
		frame.rests = append(frame.rests, middle)
		ending := rune(-1)
		if middle != "" {
			ending, _ = utf8.DecodeLastRuneInString(middle)
		}
		endings[ending] = append(endings[ending], rest)
	}
	sort.Strings(frame.rests)
	size, err := routeJSONBytes(frameRecord(frame))
	if err != nil {
		return frameSplit{}, err
	}
	best := complete
	if len(endings) > 1 {
		order := make([]rune, 0, len(endings))
		for ending := range endings {
			order = append(order, ending)
		}
		sort.Slice(order, func(i, j int) bool { return order[i] < order[j] })
		best = frameSplit{}
		for _, ending := range order {
			part, err := splitFrames(head, code, endings[ending])
			if err != nil {
				return frameSplit{}, err
			}
			best.bytes += part.bytes
			best.direct = append(best.direct, part.direct...)
			best.frames = append(best.frames, part.frames...)
		}
	}
	if size+len(",") < best.bytes {
		return frameSplit{bytes: size + len(","), frames: []encodedFrame{frame}}, nil
	}
	return best, nil
}

func frameRecord(frame encodedFrame) []any {
	rests := make([]string, len(frame.rests))
	for index, rest := range frame.rests {
		rests[index] = blobKey(rest)
	}
	return []any{string(frame.code), frame.suffix, sharedTupleChunks(rests, tupleChunkBytes)}
}

// directBytes is the size of a name's own framed record.
func directBytes(key string) int {
	return len(blobKey(key)) + len("\nB\n")
}

func routeJSONBytes(value any) (int, error) {
	payload, err := encodeRouteJSON(value)
	return len(payload), err
}

// commonSuffix returns the longest ending, in whole characters, of all values.
func commonSuffix(values []string) string {
	suffix := values[0]
	for _, value := range values[1:] {
		for !strings.HasSuffix(value, suffix) {
			_, size := utf8.DecodeRuneInString(suffix)
			suffix = suffix[size:]
		}
	}
	return suffix
}

func scoreCode(value int) byte {
	if value == 400 {
		return 'B'
	}
	if value == 1 {
		return 'X'
	}
	return 'L'
}

func collisionScores(values map[string]bool) map[string]int {
	result := make(map[string]int, len(values))
	for key, value := range values {
		if value {
			result[key] = 1
		}
	}
	return result
}

func encodedTemplateKey(key string) (string, []string) {
	key = strings.ReplaceAll(key, templateEscape, templateEscape+templateEscape)
	key = strings.ReplaceAll(key, templatePlaceholder, templateEscape+templatePlaceholder)
	locations := encodedNumericToken.FindAllStringIndex(key, -1)
	if len(locations) == 0 {
		return key, nil
	}
	var skeleton strings.Builder
	captures := make([]string, 0, len(locations))
	previous := 0
	for _, location := range locations {
		skeleton.WriteString(key[previous:location[0]])
		skeleton.WriteString(templatePlaceholder)
		captures = append(captures, key[location[0]:location[1]])
		previous = location[1]
	}
	skeleton.WriteString(key[previous:])
	return skeleton.String(), captures
}

func restoreEncodedTemplate(skeleton string, captures []string) (string, error) {
	var output strings.Builder
	runes := []rune(skeleton)
	captureIndex := 0
	for index := 0; index < len(runes); index++ {
		current := string(runes[index])
		if current == templateEscape && index+1 < len(runes) {
			next := string(runes[index+1])
			if next == templateEscape || next == templatePlaceholder {
				output.WriteRune(runes[index+1])
				index++
				continue
			}
		}
		if current == templatePlaceholder {
			if captureIndex >= len(captures) {
				return "", fmt.Errorf("template capture count is too short")
			}
			output.WriteString(captures[captureIndex])
			captureIndex++
			continue
		}
		output.WriteRune(runes[index])
	}
	if captureIndex != len(captures) {
		return "", fmt.Errorf("template capture count is too long")
	}
	return output.String(), nil
}

func tupleCaptures(tuple string) []string {
	if tuple == "" {
		return nil
	}
	return strings.Split(tuple, ",")
}

func encodedGroupData(group *encodedGroup) ([]string, []string, error) {
	if len(group.captures) == 0 {
		return nil, nil, fmt.Errorf("template group has no captures")
	}
	width := len(group.captures[0])
	constants := append([]string(nil), group.captures[0]...)
	isConstant := make([]bool, width)
	for index := range isConstant {
		isConstant[index] = true
	}
	for _, captures := range group.captures[1:] {
		if len(captures) != width {
			return nil, nil, fmt.Errorf("template capture widths differ")
		}
		for index, value := range captures {
			if constants[index] != value {
				isConstant[index] = false
			}
		}
	}
	for index := range constants {
		if !isConstant[index] {
			constants[index] = ""
		}
	}
	tuples := make([]string, 0, len(group.captures))
	seen := map[string]bool{}
	for _, captures := range group.captures {
		variables := make([]string, 0, width)
		for index, value := range captures {
			if !isConstant[index] {
				variables = append(variables, value)
			}
		}
		tuple := strings.Join(variables, ",")
		if seen[tuple] {
			return nil, nil, fmt.Errorf("correlated template tuple collision")
		}
		seen[tuple] = true
		tuples = append(tuples, tuple)
	}
	sort.Strings(tuples)
	return constants, sharedTupleChunks(tuples, tupleChunkBytes), nil
}

func sharedTupleChunks(tuples []string, maximum int) []string {
	chunks := make([]string, 0)
	var chunk strings.Builder
	chunk.WriteByte('\n')
	for _, tuple := range tuples {
		addition := tuple + "\n"
		if chunk.Len() > 1 && chunk.Len()+len(addition) > maximum {
			chunks = append(chunks, chunk.String())
			chunk.Reset()
			chunk.WriteByte('\n')
		}
		chunk.WriteString(addition)
	}
	if chunk.Len() > 1 {
		chunks = append(chunks, chunk.String())
	}
	return chunks
}

func blobKey(key string) string {
	key = strings.ReplaceAll(key, "%", "%25")
	key = strings.ReplaceAll(key, "`", "%60")
	key = strings.ReplaceAll(key, "\n", "%0A")
	return strings.ReplaceAll(key, "\r", "%0D")
}

// renderFramedBuckets writes keys that hold only ASCII letters, digits, spaces,
// "-" and "|". Neighbouring records share one newline, which keeps the info hash
// table near its raw size.
func renderFramedBuckets(bucket func(string) string, valueMaps ...map[string]int) string {
	buckets := map[string][]string{}
	for _, values := range valueMaps {
		for key, value := range values {
			name := bucket(key)
			buckets[name] = append(buckets[name], string(scoreCode(value))+key)
		}
	}
	var output strings.Builder
	output.WriteString("{")
	names := sortedMapKeys(buckets)
	for _, name := range names {
		records := buckets[name]
		sort.Strings(records)
		output.WriteString("\n  " + strconv.Quote(name) + ": `\n" + strings.Join(records, "\n") + "\n`,")
	}
	if len(names) > 0 {
		output.WriteByte('\n')
	}
	output.WriteString("}")
	return output.String()
}

func renderRawBuckets(values map[string]map[string]string) (string, error) {
	keys := sortedMapKeys(values)
	var output strings.Builder
	output.WriteString("{")
	for _, bucket := range keys {
		entries := values[bucket]
		entryKeys := sortedMapKeys(entries)
		var blob strings.Builder
		for _, entry := range entryKeys {
			blob.WriteByte('\n')
			blob.WriteString(entries[entry])
			blob.WriteByte('\n')
		}
		for _, line := range strings.Split(blob.String(), "\n") {
			if len(line) > 1024 {
				return "", fmt.Errorf("raw bucket %s line exceeds 1024 bytes", bucket)
			}
		}
		output.WriteString("\n  ")
		output.WriteString(strconv.Quote(bucket))
		output.WriteString(": `")
		output.WriteString(blob.String())
		output.WriteString("`,")
	}
	if len(keys) > 0 {
		output.WriteByte('\n')
	}
	output.WriteString("}")
	return output.String(), nil
}

func renderRouteBuckets(values map[string]map[string]any) (string, error) {
	keys := sortedMapKeys(values)
	var output strings.Builder
	output.WriteString("{")
	for _, bucket := range keys {
		payload, err := encodeRouteJSON(values[bucket])
		if err != nil {
			return "", err
		}
		wrapped, err := wrapRouteJSON(payload, jsonWrapColumn)
		if err != nil {
			return "", fmt.Errorf("route bucket %s: %w", bucket, err)
		}
		encoded := strings.ReplaceAll(wrapped, "`", `\u0060`)
		for _, line := range strings.Split(encoded, "\n") {
			if len(line) > 1024 {
				return "", fmt.Errorf("route bucket %s line exceeds 1024 bytes", bucket)
			}
		}
		output.WriteString("\n  ")
		output.WriteString(strconv.Quote(bucket))
		output.WriteString(": `")
		output.WriteString(encoded)
		output.WriteString("`,")
	}
	if len(keys) > 0 {
		output.WriteByte('\n')
	}
	output.WriteString("}")
	return output.String(), nil
}

// encodeRouteJSON leaves "&", "<" and ">" as they are: the policy is not HTML.
func encodeRouteJSON(value any) (string, error) {
	var output bytes.Buffer
	encoder := json.NewEncoder(&output)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return "", err
	}
	return strings.TrimSuffix(output.String(), "\n"), nil
}

func wrapRouteJSON(value string, target int) (string, error) {
	var output strings.Builder
	column := 0
	inString := false
	escaped := false
	for index := 0; index < len(value); index++ {
		character := value[index]
		output.WriteByte(character)
		column++
		if inString {
			if escaped {
				escaped = false
				continue
			}
			if character == '\\' {
				escaped = true
			} else if character == '"' {
				inString = false
			}
			continue
		}
		if character == '"' {
			inString = true
			continue
		}
		if column >= target && strings.ContainsRune(",:[{]}", rune(character)) {
			output.WriteByte('\n')
			column = 0
		}
	}
	if inString || escaped {
		return "", fmt.Errorf("invalid JSON string state")
	}
	return output.String(), nil
}

func sortedMapKeys[V any](values map[string]V) []string {
	keys := make([]string, 0, len(values))
	for key := range values {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	return keys
}
