package main

import (
	"os"
	"path/filepath"
	"testing"
)

// These expectations are authored independently of the encoder. In particular,
// seasons, episodes, versions and CRCs cannot be recombined across stored tuples.
func TestEncodingEngineCorpus(t *testing.T) {
	tables := Tables{
		Strict: map[string]int{
			"[g] correlated s01e02v1 [1080p x264] [1234abcd]": 400,
			"[g] correlated s02e01v2 [1080p x264] [abcd1234]": 400,
			"[g] listed s01e01v1 1080p":                       200,
			"[g] listed s02e02v2 1080p":                       200,
			"compact ¦§42":                                    400,
			"compact ¦§43":                                    400,
			"literal %60 and `":                               400,
			"galaxy.fixture.s01e01.first.light.1080p.bluray.remux.flac2.0.h.264-amber":     400,
			"galaxy.fixture.s01e02.second.wind.1080p.bluray.remux.flac2.0.h.264-amber":     400,
			"galaxy.fixture.s01e03.100%.`true`.été.1080p.bluray.remux.flac2.0.h.264-amber": 400,
			"galaxy.fixture.s01e01.opening.night.1080p.web-dl.aac2.0.h.264-cobalt":         200,
			"galaxy.fixture.s01e02.closing.day.1080p.web-dl.aac2.0.h.264-cobalt":           200,
			"galaxy.fixture.s01e03.the.interval.1080p.web-dl.aac2.0.h.264-cobalt":          200,
			"[slate] paper comet - 01 - ink [1080p]":                                       400,
			"[slate] paper comet - 02 - glue [1080p]":                                      400,
			"[slate] paper comet - 03 - thread [1080p]":                                    400,
		},
		StrictCollisions: map[string]bool{
			"[g] collision s01e01": true,
			"[g] collision s01e02": true,
			"velvet.fixture.s01e01.red.door.1080p.bluray.remux.h.264-g":    true,
			"velvet.fixture.s01e02.blue.window.1080p.bluray.remux.h.264-g": true,
			"velvet.fixture.s01e03.green.roof.1080p.bluray.remux.h.264-g":  true,
		},
		Tolerant: map[string]int{
			"g|collision s01e01": 400,
			"g|collision s01e02": 400,
			"g|velvet fixture s01e01 red door 1080p bluray remux h 264":    400,
			"g|velvet fixture s01e02 blue window 1080p bluray remux h 264": 400,
			"g|velvet fixture s01e03 green roof 1080p bluray remux h 264":  400,
		},
	}
	cases := []map[string]any{
		{"title": "[g] correlated s01e02v1 [1080p x264] [1234abcd]", "score": 400},
		{"title": "[g] correlated s02e01v2 [1080p x264] [abcd1234]", "score": 400},
		{"title": "[g] correlated s01e01v2 [1080p x264] [abcd1234]", "score": 0},
		{"title": "[g] correlated s01e02v1 [720p x264] [1234abcd]", "score": 0},
		{"title": "[g] correlated s01e02v3 [1080p x264] [1234abcd]", "score": 0},
		{"title": "[g] correlated s01e02v1 [1080p x264] [abcd1234]", "score": 0},
		{"title": "[g] listed s01e01v1 1080p", "score": 200},
		{"title": "[g] listed s02e02v2 1080p", "score": 200},
		{"title": "[g] listed s01e02v2 1080p", "score": 0},
		{"title": "compact ¦§42", "score": 400},
		{"title": "compact ¦§43", "score": 400},
		{"title": "compact §¦42", "score": 0},
		{"title": "compact ¦§44", "score": 0},
		{"title": "literal %60 and `", "score": 400},
		{"title": "literal ` and %60", "score": 0},
		{"title": "[g] collision s01e01", "group": "G", "score": 0},
		{"title": "[g] collision s01e02", "group": "G", "score": 0},
		{"title": "collision.s01e01-G", "group": "G", "score": 400, "code": "seadex_tolerant_best"},
	}
	// Names that share a start and an end. A number, a middle and an ending each
	// belong to one stored name, so no other mix of them matches.
	cases = append(cases, []map[string]any{
		{"title": "galaxy.fixture.s01e01.first.light.1080p.bluray.remux.flac2.0.h.264-amber", "score": 400},
		{"title": "Galaxy.Fixture.S01E02.Second.Wind.1080p.BluRay.REMUX.FLAC2.0.H.264-Amber.mkv", "score": 400},
		{"title": "galaxy.fixture.s01e03.100%.`true`.été.1080p.bluray.remux.flac2.0.h.264-amber", "score": 400},
		{"title": "galaxy.fixture.s01e02.closing.day.1080p.web-dl.aac2.0.h.264-cobalt", "score": 200},
		{"title": "galaxy.fixture.s01e02.first.light.1080p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "galaxy.fixture.s01e01.first.light.1080p.web-dl.aac2.0.h.264-cobalt", "score": 0},
		{"title": "galaxy.fixture.s01e01.first.light.720p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "galaxy.fixture.s01e03.100%25.%60true%60.été.1080p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "galaxy.fixture.s01e01.first.light", "score": 0},
		{"title": "galaxy.fixture.s01e01.first.light.1080p.bluray.remux.flac2.0.h.264-ambe", "score": 0},
		{"title": "galaxy.fixture.s01e01.first.light.1080p.bluray.remux.flac2.0.h.264-amber2", "score": 0},
		{"title": "galaxy.fixture.s01e01.1080p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "galaxy.fixture.s01e.1080p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "nebula.fixture.s01e01.first.light.1080p.bluray.remux.flac2.0.h.264-amber", "score": 0},
		{"title": "[slate] paper comet - 02 - glue [1080p]", "score": 400},
		{"title": "[slate] paper comet - 02 - ink [1080p]", "score": 0},
		{"title": "velvet.fixture.s01e01.red.door.1080p.bluray.remux.h.264-g", "group": "G", "score": 0},
		{"title": "velvet fixture s01e01 red door 1080p bluray remux h 264-G", "group": "G", "score": 400, "code": "seadex_tolerant_best"},
		{"title": "velvet fixture s01e02 red door 1080p bluray remux h 264-G", "group": "G", "score": 0},
	}...)
	_, strictStats, err := encodeTable(tables.Strict, collisionScores(tables.StrictCollisions))
	if err != nil {
		t.Fatal(err)
	}
	_, tolerantStats, err := encodeTable(tables.Tolerant)
	if err != nil {
		t.Fatal(err)
	}
	if strictStats.FrameEntries != 12 || tolerantStats.FrameEntries != 3 {
		t.Fatalf("frame cases are not stored in frames: strict %d, tolerant %d", strictStats.FrameEntries, tolerantStats.FrameEntries)
	}
	output := os.Getenv("SEADEX_ENGINE_CORPUS_DIR")
	if output == "" {
		output = t.TempDir()
	}
	output, err = filepath.Abs(output)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(output, 0755); err != nil {
		t.Fatal(err)
	}
	policy, err := renderPolicy(tables)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(output, "encoding-adversarial.rego")
	if err := os.WriteFile(path, []byte(policy), 0644); err != nil {
		t.Fatal(err)
	}
	writeCorpusJobs(t, filepath.Join(output, "encoding-adversarial-jobs.json"), []any{
		map[string]any{"name": "encoding-adversarial", "source": path, "cases": cases},
	})
}
