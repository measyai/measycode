package main

import (
	"context"
	"strings"
	"testing"
)

func TestCleanHTML(t *testing.T) {
	input := `<b>Fix</b> &amp; <i>solve</i> error: &quot;panic: runtime error&quot;`
	want := `Fix & solve error: "panic: runtime error"`
	if got := cleanHTML(input); got != want {
		t.Errorf("cleanHTML = %q, want %q", got, want)
	}
}

func TestCleanURL(t *testing.T) {
	// Protocol-relative
	if got := cleanURL("//duckduckgo.com"); got != "https://duckduckgo.com" {
		t.Errorf("cleanURL protocol relative = %q", got)
	}

	// Encoded target in uddg
	uddg := "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fstackoverflow.com%2Fquestions%2F123&rut=1"
	if got := cleanURL(uddg); got != "https://stackoverflow.com/questions/123" {
		t.Errorf("cleanURL uddg redirect = %q", got)
	}

	// Normal URL
	normal := "https://pkg.go.dev/net/http"
	if got := cleanURL(normal); got != normal {
		t.Errorf("cleanURL normal = %q", got)
	}
}

func TestParseDDGHTML(t *testing.T) {
	sample := `
	<div class="result results_links results_links_deep web-result ">
		<h2 class="result__title">
			<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgolang.org%2Fpkg%2Ffmt%2F">Package <b>fmt</b> - The Go Programming Language</a>
		</h2>
		<a class="result__snippet" href="#">Package fmt implements formatted I/O with functions analogous to C&#39;s printf and scanf.</a>
	</div>
	`
	items := parseDDGHTML(sample)
	if len(items) != 1 {
		t.Fatalf("parseDDGHTML extracted %d items, want 1", len(items))
	}
	if items[0].Title != "Package fmt - The Go Programming Language" {
		t.Errorf("title = %q", items[0].Title)
	}
	if items[0].URL != "https://golang.org/pkg/fmt/" {
		t.Errorf("url = %q", items[0].URL)
	}
	if !strings.Contains(items[0].Snippet, "printf") {
		t.Errorf("snippet = %q", items[0].Snippet)
	}
}

func TestParseDDGLite(t *testing.T) {
	sample := `
	<tr>
		<td>1.&nbsp;</td>
		<td>
			<a class="result-link" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgithub.com%2Fgolang%2Fgo%2Fissues%2F100">runtime: out of memory issue</a>
		</td>
	</tr>
	<tr>
		<td>&nbsp;</td>
		<td class="result-snippet">When compiling large files on 32-bit systems, the compiler runs out of memory.</td>
	</tr>
	`
	items := parseDDGLite(sample)
	if len(items) != 1 {
		t.Fatalf("parseDDGLite extracted %d items, want 1", len(items))
	}
	if items[0].Title != "runtime: out of memory issue" {
		t.Errorf("title = %q", items[0].Title)
	}
	if items[0].URL != "https://github.com/golang/go/issues/100" {
		t.Errorf("url = %q", items[0].URL)
	}
	if !strings.Contains(items[0].Snippet, "compiler runs out of memory") {
		t.Errorf("snippet = %q", items[0].Snippet)
	}
}

func TestToolSearchValidation(t *testing.T) {
	if _, err := toolSearch(context.Background(), "   "); err == nil {
		t.Error("toolSearch with empty query should fail")
	}
}

func TestExtractPageText(t *testing.T) {
	html := `
	<!DOCTYPE html>
	<html>
	<head><title>Doc</title><style>body { color: red; }</style></head>
	<body>
		<nav><a href="/">Home</a></nav>
		<header><h1>Site Header</h1></header>
		<main>
			<h2>Getting Started</h2>
			<p>Here is how to solve the issue with Go modules:</p>
			<pre>go mod tidy</pre>
		</main>
		<footer>Footer info</footer>
		<script>console.log("ignore");</script>
	</body>
	</html>
	`
	text := extractPageText(html)
	if strings.Contains(text, "console.log") {
		t.Error("extractPageText did not remove script tags")
	}
	if strings.Contains(text, "color: red") {
		t.Error("extractPageText did not remove style tags")
	}
	if strings.Contains(text, "Site Header") || strings.Contains(text, "Footer info") {
		t.Error("extractPageText did not remove header/footer tags")
	}
	if !strings.Contains(text, "Getting Started") || !strings.Contains(text, "go mod tidy") {
		t.Errorf("extractPageText missed main content: %q", text)
	}
}

func TestToolFetchValidation(t *testing.T) {
	if _, err := toolFetch(context.Background(), "   "); err == nil {
		t.Error("toolFetch with empty url should fail")
	}
}

