package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestLooksLikeLineRangePath(t *testing.T) {
	for _, tc := range []struct {
		path string
		bad  bool
	}{
		{"68,95", true},
		{"10-20", true},
		{"engine/BotSession.cs", false},
		{"68", true},
		{"README.md", false},
	} {
		if got := looksLikeLineRangePath(tc.path); got != tc.bad {
			t.Errorf("looksLikeLineRangePath(%q) = %v, want %v", tc.path, got, tc.bad)
		}
	}
}

func TestToolReadMissingFileDoesNotError(t *testing.T) {
	dir := t.TempDir()
	workDir = dir
	out, err := toolRead(filepath.Join(dir, "nope.txt"))
	if err != nil {
		t.Fatalf("missing file should return message, not error: %v", err)
	}
	if !strings.HasPrefix(out, "READ FAILED:") {
		t.Fatalf("got %q", out)
	}
}

func TestToolRemember(t *testing.T) {
	dir := t.TempDir()
	workDir = dir
	out, err := toolRemember("Chose parameter 7 for GenerateNewIdentity after reading TsCrypt API.")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(out, "saved") {
		t.Fatalf("unexpected output: %q", out)
	}
	data, err := os.ReadFile(memoryFile(dir))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), "parameter 7") {
		t.Errorf("memory file = %q", data)
	}
	block := memoryBlock(dir)
	if !strings.Contains(block, "parameter 7") {
		t.Errorf("memory block missing note: %q", block)
	}
}
