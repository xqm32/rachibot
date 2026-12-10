package dsl

import (
	"errors"
	"io"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"golang.org/x/net/html"
)

// ExtractText streams HTML from r and concatenates all text node contents,
// matching cheerio.load(html).text() without materializing a DOM tree.
func ExtractText(r io.Reader) (string, error) {
	z := html.NewTokenizer(r)
	var sb strings.Builder
	for {
		switch z.Next() {
		case html.ErrorToken:
			if err := z.Err(); err != nil && !errors.Is(err, io.EOF) {
				return "", err
			}
			return sb.String(), nil
		case html.TextToken:
			sb.Write(z.Text())
		}
	}
}

// ExtractCompactText streams HTML from r and concatenates all non-whitespace runes
// directly during tokenization without allocating a DOM tree or intermediate slices.
func ExtractCompactText(r io.Reader) (string, error) {
	z := html.NewTokenizer(r)
	var sb strings.Builder
	for {
		switch z.Next() {
		case html.ErrorToken:
			if err := z.Err(); err != nil && !errors.Is(err, io.EOF) {
				return "", err
			}
			return sb.String(), nil
		case html.TextToken:
			b := z.Text()
			for len(b) > 0 {
				ru, size := utf8.DecodeRune(b)
				b = b[size:]
				if !unicode.IsSpace(ru) {
					sb.WriteRune(ru)
				}
			}
		}
	}
}

const (
	maxHTMLStackDepth    = 256
	maxHTMLOverflowDepth = 1024
)

// ExtractElementTextByID streams HTML from r and concatenates text inside the first
// element with matching id using a bounded tag-name pushdown stack so stray closing tags
// or unclosed block/list children (<p>, <li>) do not prematurely truncate extraction.
func ExtractElementTextByID(r io.Reader, id string) (string, error) {
	z := html.NewTokenizer(r)
	var sb strings.Builder
	stack := make([]string, 0, 16)
	var overflow []string
	overflowDepth := 0
	for {
		switch z.Next() {
		case html.ErrorToken:
			if err := z.Err(); err != nil && !errors.Is(err, io.EOF) {
				return "", err
			}
			return sb.String(), nil
		case html.SelfClosingTagToken:
			if len(stack) == 0 {
				_, hasAttr := z.TagName()
				if hasAttr && hasAttrValue(z, "id", id) {
					return "", nil
				}
			}
		case html.StartTagToken:
			tagName, hasAttr := z.TagName()
			name := string(tagName)
			if len(stack) == 0 {
				if hasAttr && hasAttrValue(z, "id", id) {
					if isVoidHTMLTag(tagName) {
						return "", nil
					}
					stack = append(stack, name)
				}
				continue
			}
			if isVoidHTMLTag(tagName) {
				continue
			}
			if overflowDepth > 0 {
				overflowDepth++
				continue
			}
			if len(overflow) > 0 {
				top := overflow[len(overflow)-1]
				if (top == "p" && isBlockClosableForP(name)) || (top == "li" && name == "li") {
					overflow = overflow[:len(overflow)-1]
				}
			} else if len(stack) > 1 {
				// Auto-close implicit HTML siblings inside the captured subtree without touching root stack[0].
				top := stack[len(stack)-1]
				if (top == "p" && isBlockClosableForP(name)) || (top == "li" && name == "li") {
					stack = stack[:len(stack)-1]
				}
			}
			switch {
			case len(stack) < maxHTMLStackDepth:
				stack = append(stack, name)
			case len(overflow) < maxHTMLOverflowDepth:
				overflow = append(overflow, name)
			default:
				overflowDepth++
			}
		case html.EndTagToken:
			if len(stack) == 0 {
				continue
			}
			tagName, _ := z.TagName()
			if isVoidHTMLTag(tagName) {
				continue
			}
			if overflowDepth > 0 {
				overflowDepth--
				continue
			}
			endName := string(tagName)
			matchedOverflow := false
			for idx, openTag := range slices.Backward(overflow) {
				if openTag == endName {
					overflow = overflow[:idx]
					matchedOverflow = true
					break
				}
			}
			if matchedOverflow {
				continue
			}
			for idx, openTag := range slices.Backward(stack) {
				if openTag == endName {
					stack = stack[:idx]
					overflow = overflow[:0]
					if len(stack) == 0 {
						return sb.String(), nil
					}
					break
				}
			}
		case html.TextToken:
			if len(stack) > 0 {
				sb.Write(z.Text())
			}
		}
	}
}

func isBlockClosableForP(tag string) bool {
	switch tag {
	case "p", "div", "section", "article", "ul", "ol", "table", "blockquote", "h1", "h2", "h3", "h4", "h5", "h6":
		return true
	default:
		return false
	}
}

// ExtractOGImage streams HTML from r and returns the content attribute of
// <meta property="og:image" content="...">, stopping on match or </head>.
func ExtractOGImage(r io.Reader) (string, bool) {
	z := html.NewTokenizer(r)
	for {
		switch z.Next() {
		case html.ErrorToken:
			return "", false
		case html.StartTagToken, html.SelfClosingTagToken:
			tagName, hasAttr := z.TagName()
			if !hasAttr || string(tagName) != "meta" {
				continue
			}
			var prop, content string
			for {
				k, v, more := z.TagAttr()
				switch string(k) {
				case "property":
					prop = string(v)
				case "content":
					content = string(v)
				}
				if !more {
					break
				}
			}
			if prop == "og:image" && content != "" {
				return content, true
			}
		case html.EndTagToken:
			tagName, _ := z.TagName()
			if string(tagName) == "head" {
				return "", false
			}
		}
	}
}

func hasAttrValue(z *html.Tokenizer, key, want string) bool {
	for {
		k, v, more := z.TagAttr()
		if string(k) == key && string(v) == want {
			return true
		}
		if !more {
			return false
		}
	}
}

func isVoidHTMLTag(name []byte) bool {
	switch string(name) {
	case "area", "base", "br", "col", "embed", "hr", "img", "input",
		"link", "meta", "param", "source", "track", "wbr":
		return true
	default:
		return false
	}
}
