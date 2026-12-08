package dsl

import (
	"io"
	"strings"
	"unicode"

	"golang.org/x/net/html"
)

// ExtractText parses HTML from r and concatenates all text node contents,
// matching cheerio.load(html).text().
func ExtractText(r io.Reader) (string, error) {
	doc, err := html.Parse(r)
	if err != nil {
		return "", err
	}
	var sb strings.Builder
	collectText(doc, &sb)
	return sb.String(), nil
}

// ExtractCompactText parses HTML from r and concatenates all non-whitespace runes
// directly during tree traversal, avoiding intermediate string and slice allocations.
func ExtractCompactText(r io.Reader) (string, error) {
	doc, err := html.Parse(r)
	if err != nil {
		return "", err
	}
	var sb strings.Builder
	collectCompactText(doc, &sb)
	return sb.String(), nil
}

// ExtractElementTextByID parses HTML from r and concatenates text inside the first element with matching id.
func ExtractElementTextByID(r io.Reader, id string) (string, error) {
	doc, err := html.Parse(r)
	if err != nil {
		return "", err
	}
	target := findByID(doc, id)
	if target == nil {
		return "", nil
	}
	var sb strings.Builder
	collectText(target, &sb)
	return sb.String(), nil
}

// ExtractOGImage extracts the content attribute of <meta property="og:image" content="...">.
func ExtractOGImage(r io.Reader) (string, bool) {
	doc, err := html.Parse(r)
	if err != nil {
		return "", false
	}
	return findOGImage(doc)
}

func findOGImage(n *html.Node) (string, bool) {
	if n.Type == html.ElementNode && n.Data == "meta" {
		var prop, content string
		for _, attr := range n.Attr {
			switch attr.Key {
			case "property":
				prop = attr.Val
			case "content":
				content = attr.Val
			}
		}
		if prop == "og:image" && content != "" {
			return content, true
		}
	}
	for c := n.FirstChild; c != nil; c = c.NextSibling {
		if url, ok := findOGImage(c); ok {
			return url, true
		}
	}
	return "", false
}

func findByID(n *html.Node, id string) *html.Node {
	if n.Type == html.ElementNode {
		for _, attr := range n.Attr {
			if attr.Key == "id" && attr.Val == id {
				return n
			}
		}
	}
	for c := n.FirstChild; c != nil; c = c.NextSibling {
		if found := findByID(c, id); found != nil {
			return found
		}
	}
	return nil
}

func collectText(n *html.Node, sb *strings.Builder) {
	if n.Type == html.TextNode {
		sb.WriteString(n.Data)
	}
	for c := n.FirstChild; c != nil; c = c.NextSibling {
		collectText(c, sb)
	}
}

func collectCompactText(n *html.Node, sb *strings.Builder) {
	if n.Type == html.TextNode {
		for _, r := range n.Data {
			if !unicode.IsSpace(r) {
				sb.WriteRune(r)
			}
		}
	}
	for c := n.FirstChild; c != nil; c = c.NextSibling {
		collectCompactText(c, sb)
	}
}
