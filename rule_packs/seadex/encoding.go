package main

import (
	"fmt"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	templateEscape      = "¦"
	templatePlaceholder = "§"
	maxFramedName       = 400
	maxPolicyColumns    = 1024
	valueLineBytes      = 500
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

// sharedRecord is the text that names have in common beside their route, with
// the framed list of what is particular to each of them.
type sharedRecord struct {
	code   byte
	common string
	values string
}

// sharedTable holds records by bucket and route. A route is a template's
// skeleton or a frame's head.
type sharedTable map[string]map[string][]sharedRecord

func (table sharedTable) add(route string, record sharedRecord) {
	bucket := bucketIdentifier(route)
	if table[bucket] == nil {
		table[bucket] = map[string][]sharedRecord{}
	}
	table[bucket][route] = append(table[bucket][route], record)
}

type encodedTable struct {
	direct map[string]map[string]string
	frames sharedTable
	routes sharedTable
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
	strictFrames, err := renderSharedBuckets(strict.frames)
	if err != nil {
		return "", EncodingStats{}, err
	}
	strictRoutes, err := renderSharedBuckets(strict.routes)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantDirect, err := renderRawBuckets(tolerant.direct)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantFrames, err := renderSharedBuckets(tolerant.frames)
	if err != nil {
		return "", EncodingStats{}, err
	}
	tolerantRoutes, err := renderSharedBuckets(tolerant.routes)
	if err != nil {
		return "", EncodingStats{}, err
	}
	infoHashes := renderFramedBuckets(func(key string) string { return key[:1] }, tables.InfoHash)
	torrentIDs := renderTorrentIDs(tables.TorrentID)
	torrentSizes := renderFramedBuckets(func(key string) string { return key[:2] }, tables.TorrentSize)
	batches := renderFramedBuckets(bucketIdentifier, tables.Batch)
	listings := renderFramedBuckets(bucketIdentifier, tables.TrackerListing)
	policy := strings.NewReplacer(
		"__INFO_HASHES__", infoHashes,
		"__TORRENT_IDS__", torrentIDs,
		"__TORRENT_SIZES__", torrentSizes,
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
			if strings.Contains(key, "\t") {
				return encodedTable{}, EncodingStats{}, fmt.Errorf("name %q contains a tab", key)
			}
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
		frames: sharedTable{},
		routes: sharedTable{},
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
		constants, tuples, err := encodedGroupData(group)
		if err != nil {
			return encodedTable{}, EncodingStats{}, err
		}
		result.routes.add(group.skeleton, sharedRecord{
			code:   group.code,
			common: strings.Join(constants, ","),
			values: spacedTuples(tuples),
		})
	}
	stats.RouteBuckets = len(result.routes)
	frames, direct := frameNames(single)
	for head, group := range frames {
		for _, frame := range group {
			result.frames.add(head, frameRecord(frame))
			stats.FrameEntries += len(frame.rests)
			stats.FrameGroups++
		}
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
func frameNames(names []encodedName) (map[string][]encodedFrame, []encodedName) {
	type headGroup map[byte][]string
	groups := map[string]headGroup{}
	direct := []encodedName{}
	for _, name := range names {
		head := encodedFrameHead.FindString(name.key)
		// A frame adds text to the policy line of a long name, and puts the rest at
		// the start of a line.
		rest := strings.TrimPrefix(name.key, head)
		if head == "" || len(name.key) > maxFramedName || isPackageLine(rest) {
			direct = append(direct, name)
			continue
		}
		if groups[head] == nil {
			groups[head] = headGroup{}
		}
		groups[head][name.code] = append(groups[head][name.code], rest)
	}
	frames := map[string][]encodedFrame{}
	for _, head := range sortedMapKeys(groups) {
		group := []encodedFrame{}
		framed, complete := len(routeText(head)), 0
		left, all := []encodedName{}, []encodedName{}
		for _, code := range []byte{'B', 'L', 'X'} {
			rests := groups[head][code]
			if len(rests) == 0 {
				continue
			}
			split := splitFrames(head, code, rests)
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
	return frames, direct
}

type frameSplit struct {
	bytes  int
	direct []string
	frames []encodedFrame
}

// splitFrames compares one frame for all rests with separate frames for each
// longer ending, and returns the smaller form.
func splitFrames(head string, code byte, rests []string) frameSplit {
	complete := frameSplit{direct: rests}
	for _, rest := range rests {
		complete.bytes += directBytes(head + rest)
	}
	if len(rests) < 2 {
		return complete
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
	best := complete
	if len(endings) > 1 {
		order := make([]rune, 0, len(endings))
		for ending := range endings {
			order = append(order, ending)
		}
		sort.Slice(order, func(i, j int) bool { return order[i] < order[j] })
		best = frameSplit{}
		for _, ending := range order {
			part := splitFrames(head, code, endings[ending])
			best.bytes += part.bytes
			best.direct = append(best.direct, part.direct...)
			best.frames = append(best.frames, part.frames...)
		}
	}
	if size := len(recordText(frameRecord(frame))); size < best.bytes {
		return frameSplit{bytes: size, frames: []encodedFrame{frame}}
	}
	return best
}

func frameRecord(frame encodedFrame) sharedRecord {
	var values strings.Builder
	values.WriteByte('\n')
	for _, rest := range frame.rests {
		values.WriteString(blobKey(rest) + "\n")
	}
	return sharedRecord{code: frame.code, common: blobKey(frame.suffix), values: values.String()}
}

// spacedTuples frames each tuple with spaces. A line break stands between two
// spaces, so it never touches a tuple.
func spacedTuples(tuples []string) string {
	var values strings.Builder
	values.WriteByte(' ')
	column := 1
	for _, tuple := range tuples {
		if column > 1 && column+len(tuple) > valueLineBytes {
			values.WriteString("\n ")
			column = 1
		}
		values.WriteString(tuple + " ")
		column += len(tuple) + 1
	}
	return values.String()
}

// routeText starts a route's records and recordText adds one. No name contains
// a tab, and values start with a space or a line break, so neither text occurs
// inside another record. The "=" keeps a route from opening its line.
func routeText(route string) string {
	return "\t\n\t=" + blobKey(route)
}

func recordText(record sharedRecord) string {
	return "\t" + string(record.code) + record.common + "\t" + record.values
}

// directBytes is the size of a name's own framed record.
func directBytes(key string) int {
	return len(blobKey(key)) + len("\nB\n")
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
	return constants, tuples, nil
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

// renderTorrentIDs gives each tracker its own framed buckets, by the last digit
// of the ID: the first digits of a tracker's IDs are nearly all the same.
func renderTorrentIDs(tables map[Tracker]map[string]int) string {
	var output strings.Builder
	output.WriteString("{")
	for _, tracker := range sortedMapKeys(tables) {
		buckets := renderFramedBuckets(func(id string) string { return id[len(id)-1:] }, tables[tracker])
		output.WriteString("\n" + strconv.Quote(string(tracker)) + ": " + buckets + ",")
	}
	if len(tables) > 0 {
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
		if err := writeBucket(&output, bucket, blob.String()); err != nil {
			return "", err
		}
	}
	if len(keys) > 0 {
		output.WriteByte('\n')
	}
	output.WriteString("}")
	return output.String(), nil
}

func renderSharedBuckets(table sharedTable) (string, error) {
	keys := sortedMapKeys(table)
	var output strings.Builder
	output.WriteString("{")
	for _, bucket := range keys {
		var blob strings.Builder
		for _, route := range sortedMapKeys(table[bucket]) {
			blob.WriteString(routeText(route))
			for _, record := range table[bucket][route] {
				blob.WriteString(recordText(record))
			}
		}
		if err := writeBucket(&output, bucket, blob.String()); err != nil {
			return "", err
		}
	}
	if len(keys) > 0 {
		output.WriteByte('\n')
	}
	output.WriteString("}")
	return output.String(), nil
}

// isPackageLine reports whether a host that sets the policy's package would take
// the line for a package declaration. Such a host reads lines, not raw strings.
func isPackageLine(line string) bool {
	return strings.HasPrefix(strings.TrimSpace(line), "package ")
}

// writeBucket refuses a line that the policy lexer rejects or a host rewrites.
// The lexer counts a tab as four columns.
func writeBucket(output *strings.Builder, bucket, blob string) error {
	for _, line := range strings.Split(blob, "\n") {
		if len(line)+3*strings.Count(line, "\t") > maxPolicyColumns {
			return fmt.Errorf("bucket %s line exceeds %d columns", bucket, maxPolicyColumns)
		}
		if isPackageLine(line) {
			return fmt.Errorf("bucket %s has a line that reads as a package declaration", bucket)
		}
	}
	output.WriteString("\n  " + strconv.Quote(bucket) + ": `" + blob + "`,")
	return nil
}

func sortedMapKeys[K ~string, V any](values map[K]V) []K {
	keys := make([]K, 0, len(values))
	for key := range values {
		keys = append(keys, key)
	}
	slices.Sort(keys)
	return keys
}
