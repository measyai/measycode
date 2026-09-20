package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	measyai "github.com/measyai/Go-SDK"
)

const maxMemory = 12000

func memoryFile(dir string) string {
	return filepath.Join(dir, ".measycode", "memory.md")
}

// memoryBlock is appended to the system prompt when the project has saved notes.
func memoryBlock(dir string) string {
	text, err := readMemoryFile(dir)
	if err != nil || text == "" {
		return ""
	}
	return fmt.Sprintf(`

Project memory (from .measycode/memory.md — facts and reasoning from earlier work in this repo; trust but verify against the code):

%s`, text)
}

func readMemoryFile(dir string) (string, error) {
	data, err := os.ReadFile(memoryFile(dir))
	if err != nil {
		if os.IsNotExist(err) {
			return "", nil
		}
		return "", err
	}
	text := strings.TrimSpace(string(data))
	if text == "" {
		return "", nil
	}
	if len(text) > maxMemory {
		text = text[len(text)-maxMemory:]
		if i := strings.Index(text, "\n"); i >= 0 {
			text = text[i+1:]
		}
		text = "[...older memory truncated...]\n\n" + text
	}
	return text, nil
}

func toolRemember(note string) (string, error) {
	note = strings.TrimSpace(note)
	if note == "" {
		return "", fmt.Errorf("remember needs a note")
	}

	path := memoryFile(workDir)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return "", err
	}

	entry := fmt.Sprintf("\n\n## %s\n\n%s", time.Now().Format("2006-01-02 15:04"), note)
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return "", err
	}
	if _, err := f.WriteString(entry); err != nil {
		f.Close()
		return "", err
	}
	if err := f.Close(); err != nil {
		return "", err
	}

	toolStart(cWrite, "Remember", firstLine(note, 60))
	toolBody(note, 8)
	toolResult(cOK, fmt.Sprintf("saved %d bytes", len(note)))
	return fmt.Sprintf("saved to .measycode/memory.md (%d bytes)", len(note)), nil
}

func firstLine(s string, max int) string {
	s = strings.Split(s, "\n")[0]
	s = strings.TrimSpace(s)
	if len(s) > max {
		return s[:max-1] + "…"
	}
	return s
}

func refreshHistorySystem(history *[]measyai.Message) {
	if history == nil || len(*history) == 0 {
		return
	}
	(*history)[0] = measyai.Message{Role: "system", Content: systemPrompt(workDir)}
}
