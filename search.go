package main

import (
	"context"
	"encoding/json"
	"fmt"
	"html"
	"io"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"time"
)

const (
	maxSearchResults = 6
	searchTimeout    = 15 * time.Second
	searchUserAgent  = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
)

type searchResultItem struct {
	Title   string
	URL     string
	Snippet string
}

var (
	reHTMLTag = regexp.MustCompile(`<[^>]*>`)
	// Match DuckDuckGo HTML results
	reDDGHTMLTitle = regexp.MustCompile(`(?s)<a[^>]+class="[^"]*result__a[^"]*"[^>]+href="([^"]+)"[^>]*>(.*?)</a>`)
	reDDGHTMLSnip  = regexp.MustCompile(`(?s)<(?:a|div)[^>]+class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</(?:a|div)>`)
	// Match DuckDuckGo Lite results
	reDDGLiteTitle = regexp.MustCompile(`(?s)<a[^>]+class="[^"]*result-link[^"]*"[^>]+href="([^"]+)"[^>]*>(.*?)</a>`)
	reDDGLiteSnip  = regexp.MustCompile(`(?s)<td[^>]+class="[^"]*result-snippet[^"]*"[^>]*>(.*?)</td>`)
	// Match page content cleanup for fetch
	reScript = regexp.MustCompile(`(?si)<script[^>]*>.*?</script>`)
	reStyle  = regexp.MustCompile(`(?si)<style[^>]*>.*?</style>`)
	reHead   = regexp.MustCompile(`(?si)<head[^>]*>.*?</head>`)
	reNav    = regexp.MustCompile(`(?si)<(?:nav|header|footer)[^>]*>.*?</(?:nav|header|footer)>`)
	reBreak  = regexp.MustCompile(`(?i)<(?:br|p|div|h[1-6]|li|tr)[^>]*>`)
)

func extractPageText(rawHTML string) string {
	rawHTML = reScript.ReplaceAllString(rawHTML, "")
	rawHTML = reStyle.ReplaceAllString(rawHTML, "")
	rawHTML = reHead.ReplaceAllString(rawHTML, "")
	rawHTML = reNav.ReplaceAllString(rawHTML, "")
	rawHTML = reBreak.ReplaceAllString(rawHTML, "\n")
	text := cleanHTML(rawHTML)
	lines := strings.Split(text, "\n")
	var cleanLines []string
	for _, l := range lines {
		l = strings.TrimSpace(l)
		if l != "" {
			cleanLines = append(cleanLines, l)
		}
	}
	return strings.Join(cleanLines, "\n")
}

func cleanHTML(s string) string {
	s = reHTMLTag.ReplaceAllString(s, "")
	s = html.UnescapeString(s)
	return strings.Join(strings.Fields(s), " ")
}

func cleanURL(raw string) string {
	raw = strings.TrimSpace(raw)
	if strings.HasPrefix(raw, "//") {
		raw = "https:" + raw
	}
	if strings.Contains(raw, "uddg=") {
		if u, err := url.Parse(raw); err == nil {
			if realURL := u.Query().Get("uddg"); realURL != "" {
				return realURL
			}
		}
	}
	return raw
}

// toolSearch searches the web for documentation, solutions, error messages and code.
func toolSearch(ctx context.Context, query string) (string, error) {
	query = strings.TrimSpace(query)
	if query == "" {
		return "", fmt.Errorf("search needs a query")
	}

	toolStart(cSearch, "Search", query)
	if !approveRead("Search", query) {
		return "", errDenied
	}

	sp := startSpinner("searching")
	results, err := performWebSearch(ctx, query)
	sp.Stop()

	if err != nil {
		toolResult(cErr, err.Error())
		return fmt.Sprintf("search failed: %v", err), nil
	}

	if len(results) == 0 {
		toolResult(cSearch, "no results")
		return fmt.Sprintf("No search results found for %q.", query), nil
	}

	toolResult(cSearch, fmt.Sprintf("found %d results", len(results)))

	var uiLines []string
	for i, r := range results {
		uiLines = append(uiLines, fmt.Sprintf("%d. %s", i+1, r.Title))
		if r.URL != "" {
			uiLines = append(uiLines, "   "+r.URL)
		}
	}
	toolBody(strings.Join(uiLines, "\n"), 10)

	var sb strings.Builder
	sb.WriteString(fmt.Sprintf("Search results for %q:\n\n", query))
	for i, r := range results {
		sb.WriteString(fmt.Sprintf("%d. %s\n", i+1, r.Title))
		if r.URL != "" {
			sb.WriteString(fmt.Sprintf("   URL: %s\n", r.URL))
		}
		if r.Snippet != "" {
			sb.WriteString(fmt.Sprintf("   Snippet: %s\n", r.Snippet))
		}
		sb.WriteString("\n")
	}

	return strings.TrimRight(sb.String(), "\n"), nil
}

const maxFetchSize = 64 << 10 // 64 KB

// toolFetch fetches readable text content from a web page URL.
func toolFetch(ctx context.Context, rawURL string) (string, error) {
	rawURL = strings.TrimSpace(rawURL)
	if rawURL == "" {
		return "", fmt.Errorf("fetch needs a url")
	}
	if !strings.HasPrefix(rawURL, "http://") && !strings.HasPrefix(rawURL, "https://") {
		rawURL = "https://" + rawURL
	}

	toolStart(cSearch, "Fetch", rawURL)
	if !approveRead("Fetch", rawURL) {
		return "", errDenied
	}

	sp := startSpinner("fetching")
	fCtx, cancel := context.WithTimeout(ctx, searchTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(fCtx, "GET", rawURL, nil)
	if err != nil {
		sp.Stop()
		toolResult(cErr, err.Error())
		return fmt.Sprintf("fetch failed: %v", err), nil
	}
	req.Header.Set("User-Agent", searchUserAgent)
	req.Header.Set("Accept", "text/html,text/plain,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8")

	resp, err := http.DefaultClient.Do(req)
	sp.Stop()
	if err != nil {
		toolResult(cErr, err.Error())
		return fmt.Sprintf("fetch failed: %v", err), nil
	}
	defer resp.Body.Close()

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		toolResult(cErr, fmt.Sprintf("HTTP %d", resp.StatusCode))
		return fmt.Sprintf("fetch failed with HTTP %d %s", resp.StatusCode, resp.Status), nil
	}

	bodyBytes, err := io.ReadAll(io.LimitReader(resp.Body, 512<<10))
	if err != nil {
		toolResult(cErr, err.Error())
		return fmt.Sprintf("reading page failed: %v", err), nil
	}

	contentType := resp.Header.Get("Content-Type")
	var content string
	if strings.Contains(contentType, "json") || strings.Contains(contentType, "plain") {
		content = string(bodyBytes)
	} else {
		content = extractPageText(string(bodyBytes))
	}

	if len(content) > maxFetchSize {
		content = content[:maxFetchSize] + "\n... [truncated]"
	}

	toolResult(cSearch, fmt.Sprintf("fetched %d bytes", len(content)))
	toolBody(content, 10)
	return content, nil
}

func performWebSearch(ctx context.Context, query string) ([]searchResultItem, error) {
	sCtx, cancel := context.WithTimeout(ctx, searchTimeout)
	defer cancel()

	// 1. Try DuckDuckGo HTML
	results, err := searchDDGHTML(sCtx, query)
	if err == nil && len(results) > 0 {
		return results, nil
	}

	// 2. Try DuckDuckGo Lite
	results, err = searchDDGLite(sCtx, query)
	if err == nil && len(results) > 0 {
		return results, nil
	}

	// 3. Try DuckDuckGo Instant Answer API
	results, err = searchDDGAPI(sCtx, query)
	if err == nil && len(results) > 0 {
		return results, nil
	}

	return nil, err
}

func searchDDGHTML(ctx context.Context, query string) ([]searchResultItem, error) {
	form := url.Values{"q": {query}}
	req, err := http.NewRequestWithContext(ctx, "POST", "https://html.duckduckgo.com/html/", strings.NewReader(form.Encode()))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	req.Header.Set("User-Agent", searchUserAgent)
	req.Header.Set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
	req.Header.Set("Accept-Language", "en-US,en;q=0.9")

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}

	bodyBytes, err := io.ReadAll(io.LimitReader(resp.Body, 512<<10))
	if err != nil {
		return nil, err
	}

	return parseDDGHTML(string(bodyBytes)), nil
}

func parseDDGHTML(htmlContent string) []searchResultItem {
	titleMatches := reDDGHTMLTitle.FindAllStringSubmatch(htmlContent, maxSearchResults*2)
	snipMatches := reDDGHTMLSnip.FindAllStringSubmatch(htmlContent, maxSearchResults*2)

	var items []searchResultItem
	for i := 0; i < len(titleMatches) && len(items) < maxSearchResults; i++ {
		rawURL := titleMatches[i][1]
		title := cleanHTML(titleMatches[i][2])
		targetURL := cleanURL(rawURL)

		snippet := ""
		if i < len(snipMatches) {
			snippet = cleanHTML(snipMatches[i][1])
		}

		if title != "" && targetURL != "" {
			items = append(items, searchResultItem{
				Title:   title,
				URL:     targetURL,
				Snippet: snippet,
			})
		}
	}
	return items
}

func searchDDGLite(ctx context.Context, query string) ([]searchResultItem, error) {
	form := url.Values{"q": {query}}
	req, err := http.NewRequestWithContext(ctx, "POST", "https://lite.duckduckgo.com/lite/", strings.NewReader(form.Encode()))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	req.Header.Set("User-Agent", searchUserAgent)
	req.Header.Set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
	req.Header.Set("Accept-Language", "en-US,en;q=0.9")

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}

	bodyBytes, err := io.ReadAll(io.LimitReader(resp.Body, 512<<10))
	if err != nil {
		return nil, err
	}

	return parseDDGLite(string(bodyBytes)), nil
}

func parseDDGLite(htmlContent string) []searchResultItem {
	titleMatches := reDDGLiteTitle.FindAllStringSubmatch(htmlContent, maxSearchResults*2)
	snipMatches := reDDGLiteSnip.FindAllStringSubmatch(htmlContent, maxSearchResults*2)

	var items []searchResultItem
	for i := 0; i < len(titleMatches) && len(items) < maxSearchResults; i++ {
		rawURL := titleMatches[i][1]
		title := cleanHTML(titleMatches[i][2])
		targetURL := cleanURL(rawURL)

		snippet := ""
		if i < len(snipMatches) {
			snippet = cleanHTML(snipMatches[i][1])
		}

		if title != "" && targetURL != "" {
			items = append(items, searchResultItem{
				Title:   title,
				URL:     targetURL,
				Snippet: snippet,
			})
		}
	}
	return items
}

type ddgAPIResponse struct {
	Heading       string `json:"Heading"`
	AbstractText  string `json:"AbstractText"`
	AbstractURL   string `json:"AbstractURL"`
	RelatedTopics []struct {
		Text     string `json:"Text"`
		FirstURL string `json:"FirstURL"`
	} `json:"RelatedTopics"`
}

func searchDDGAPI(ctx context.Context, query string) ([]searchResultItem, error) {
	apiURL := "https://api.duckduckgo.com/?q=" + url.QueryEscape(query) + "&format=json&no_html=1&skip_disambig=1"
	req, err := http.NewRequestWithContext(ctx, "GET", apiURL, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", searchUserAgent)

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	var apiResp ddgAPIResponse
	if err := json.NewDecoder(resp.Body).Decode(&apiResp); err != nil {
		return nil, err
	}

	var items []searchResultItem
	if apiResp.AbstractText != "" {
		items = append(items, searchResultItem{
			Title:   apiResp.Heading,
			URL:     apiResp.AbstractURL,
			Snippet: apiResp.AbstractText,
		})
	}
	for _, topic := range apiResp.RelatedTopics {
		if len(items) >= maxSearchResults {
			break
		}
		if topic.Text != "" {
			items = append(items, searchResultItem{
				Title:   topic.Text,
				URL:     topic.FirstURL,
				Snippet: topic.Text,
			})
		}
	}
	return items, nil
}
