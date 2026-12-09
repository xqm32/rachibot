package dsl

import (
	"errors"
	"io"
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

// ExtractElementTextByID streams HTML from r and concatenates text inside the first
// element with matching id, stopping as soon as that element closes.
func ExtractElementTextByID(r io.Reader, id string) (string, error) {
	z := html.NewTokenizer(r)
	var sb strings.Builder
	depth := 0
	for {
		switch z.Next() {
		case html.ErrorToken:
			if err := z.Err(); err != nil && !errors.Is(err, io.EOF) {
				return "", err
			}
			return sb.String(), nil
		case html.StartTagToken:
			tagName, hasAttr := z.TagName()
			if depth == 0 {
				if hasAttr && hasAttrValue(z, "id", id) {
					if isVoidHTMLTag(tagName) {
						return "", nil
					}
					depth = 1
				}
			} else if !isVoidHTMLTag(tagName) {
				depth++
			}
		case html.EndTagToken:
			if depth > 0 {
				depth--
				if depth == 0 {
					return sb.String(), nil
				}
			}
		case html.TextToken:
			if depth > 0 {
				sb.Write(z.Text())
			}
		}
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
