package telegram

import (
	"strings"
	"unicode"
	"unicode/utf8"
)

func escapeTelegramHTML(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		switch s[i] {
		case '&':
			b.WriteString("&amp;")
		case '<':
			b.WriteString("&lt;")
		case '>':
			b.WriteString("&gt;")
		default:
			b.WriteByte(s[i])
		}
	}
	return b.String()
}

func escapeTelegramAttr(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		switch s[i] {
		case '&':
			b.WriteString("&amp;")
		case '<':
			b.WriteString("&lt;")
		case '>':
			b.WriteString("&gt;")
		case '"':
			b.WriteString("&quot;")
		default:
			b.WriteByte(s[i])
		}
	}
	return b.String()
}

// markdownToTelegramHTML converts common Markdown (fenced code blocks, inline code,
// ATX headings, links, bold, strikethrough, and asterisk italics) into Telegram Bot API HTML.
// Underscores are preserved literally to avoid mangling snake_case identifiers.
func markdownToTelegramHTML(s string) string {
	normalized := strings.ReplaceAll(s, "\r\n", "\n")
	normalized = strings.ReplaceAll(normalized, "\r", "\n")
	lines := strings.Split(normalized, "\n")

	var out strings.Builder
	out.Grow(len(normalized) + len(normalized)/8)

	inFence := false
	fenceLang := ""
	var codeBuf strings.Builder

	flushLineBreak := func() {
		if out.Len() > 0 {
			out.WriteByte('\n')
		}
	}

	for i, line := range lines {
		if !inFence {
			if lang, ok := parseFenceOpen(line); ok {
				inFence = true
				fenceLang = lang
				codeBuf.Reset()
				continue
			}
			flushLineBreak()
			if heading, ok := parseATXHeading(line); ok {
				out.WriteString("<b>")
				out.WriteString(renderInlineMarkdownHTML(heading, true))
				out.WriteString("</b>")
			} else {
				out.WriteString(renderInlineMarkdownHTML(line, true))
			}
			_ = i
			continue
		}

		if isFenceClose(line) {
			flushLineBreak()
			writeCodeBlockHTML(&out, fenceLang, codeBuf.String())
			inFence = false
			fenceLang = ""
			codeBuf.Reset()
			continue
		}
		if codeBuf.Len() > 0 {
			codeBuf.WriteByte('\n')
		}
		codeBuf.WriteString(line)
	}

	if inFence {
		flushLineBreak()
		writeCodeBlockHTML(&out, fenceLang, codeBuf.String())
	}
	return out.String()
}

func writeCodeBlockHTML(b *strings.Builder, lang, code string) {
	if lang != "" {
		b.WriteString(`<pre><code class="language-`)
		b.WriteString(escapeTelegramAttr(lang))
		b.WriteString(`">`)
	} else {
		b.WriteString("<pre><code>")
	}
	b.WriteString(escapeTelegramHTML(code))
	b.WriteString("</code></pre>")
}

func parseFenceOpen(line string) (lang string, ok bool) {
	trimmed := trimUpTo3Spaces(line)
	if !strings.HasPrefix(trimmed, "```") {
		return "", false
	}
	rest := strings.TrimSpace(trimmed[3:])
	if strings.ContainsRune(rest, '`') {
		return "", false
	}
	for _, r := range rest {
		if !unicode.IsLetter(r) && !unicode.IsDigit(r) && r != '-' && r != '_' && r != '+' && r != '.' {
			return "", false
		}
	}
	return rest, true
}

func isFenceClose(line string) bool {
	trimmed := trimUpTo3Spaces(line)
	if !strings.HasPrefix(trimmed, "```") {
		return false
	}
	for _, r := range trimmed[3:] {
		if r != '`' && r != ' ' && r != '\t' {
			return false
		}
	}
	return true
}

func trimUpTo3Spaces(s string) string {
	n := 0
	for n < 3 && n < len(s) && s[n] == ' ' {
		n++
	}
	return s[n:]
}

func parseATXHeading(line string) (title string, ok bool) {
	trimmed := trimUpTo3Spaces(line)
	hashes := 0
	for hashes < len(trimmed) && hashes < 7 && trimmed[hashes] == '#' {
		hashes++
	}
	if hashes == 0 || hashes > 6 || hashes >= len(trimmed) {
		return "", false
	}
	if trimmed[hashes] != ' ' && trimmed[hashes] != '\t' {
		return "", false
	}
	body := strings.TrimSpace(trimmed[hashes+1:])
	if body == "" {
		return "", false
	}
	return body, true
}

func renderInlineMarkdownHTML(s string, allowLinks bool) string {
	var b strings.Builder
	b.Grow(len(s))

	for i := 0; i < len(s); {
		switch s[i] {
		case '`':
			if closeIdx := strings.IndexByte(s[i+1:], '`'); closeIdx >= 0 {
				end := i + 1 + closeIdx
				b.WriteString("<code>")
				b.WriteString(escapeTelegramHTML(s[i+1 : end]))
				b.WriteString("</code>")
				i = end + 1
				continue
			}
			b.WriteByte('`')
			i++

		case '[':
			if allowLinks {
				if label, href, next, ok := parseInlineLink(s, i); ok {
					b.WriteString(`<a href="`)
					b.WriteString(escapeTelegramAttr(href))
					b.WriteString(`">`)
					b.WriteString(renderInlineMarkdownHTML(label, false))
					b.WriteString("</a>")
					i = next
					continue
				}
			}
			b.WriteByte('[')
			i++

		case '*':
			if i+2 < len(s) && s[i+1] == '*' && s[i+2] == '*' {
				if inner, next, ok := findDelimitedSpan(s, i, "***", allowLinks); ok {
					b.WriteString("<b><i>")
					b.WriteString(renderInlineMarkdownHTML(inner, allowLinks))
					b.WriteString("</i></b>")
					i = next
					continue
				}
			}
			if i+1 < len(s) && s[i+1] == '*' {
				if inner, next, ok := findDelimitedSpan(s, i, "**", allowLinks); ok {
					b.WriteString("<b>")
					b.WriteString(renderInlineMarkdownHTML(inner, allowLinks))
					b.WriteString("</b>")
					i = next
					continue
				}
				b.WriteString("**")
				i += 2
				continue
			}
			if inner, next, ok := findSingleStarSpan(s, i, allowLinks); ok {
				b.WriteString("<i>")
				b.WriteString(renderInlineMarkdownHTML(inner, allowLinks))
				b.WriteString("</i>")
				i = next
				continue
			}
			b.WriteByte('*')
			i++

		case '~':
			if i+1 < len(s) && s[i+1] == '~' {
				if inner, next, ok := findDelimitedSpan(s, i, "~~", allowLinks); ok {
					b.WriteString("<s>")
					b.WriteString(renderInlineMarkdownHTML(inner, allowLinks))
					b.WriteString("</s>")
					i = next
					continue
				}
				b.WriteString("~~")
				i += 2
				continue
			}
			b.WriteByte('~')
			i++

		case '&':
			b.WriteString("&amp;")
			i++
		case '<':
			b.WriteString("&lt;")
			i++
		case '>':
			b.WriteString("&gt;")
			i++
		default:
			b.WriteByte(s[i])
			i++
		}
	}
	return b.String()
}

func parseInlineLink(s string, start int) (label, href string, next int, ok bool) {
	depth := 1
	closeBracket := -1
	for i := start + 1; i < len(s); i++ {
		if s[i] == '[' {
			depth++
		} else if s[i] == ']' {
			depth--
			if depth == 0 {
				closeBracket = i
				break
			}
		}
	}
	if closeBracket < 0 || closeBracket+1 >= len(s) || s[closeBracket+1] != '(' {
		return "", "", 0, false
	}
	parenDepth := 1
	closeParen := -1
	for i := closeBracket + 2; i < len(s); {
		r, size := utf8.DecodeRuneInString(s[i:])
		switch {
		case r == '(':
			parenDepth++
		case r == ')':
			parenDepth--
			if parenDepth == 0 {
				closeParen = i
			}
		case unicode.IsSpace(r):
			return "", "", 0, false
		}
		if closeParen >= 0 {
			break
		}
		i += size
	}
	if closeParen < 0 {
		return "", "", 0, false
	}
	label = s[start+1 : closeBracket]
	href = s[closeBracket+2 : closeParen]
	if label == "" || (!strings.HasPrefix(href, "http://") && !strings.HasPrefix(href, "https://")) {
		return "", "", 0, false
	}
	return label, href, closeParen + 1, true
}

func skipInlineProtectedSpan(s string, i int, allowLinks bool) (int, bool) {
	switch s[i] {
	case '`':
		if closeIdx := strings.IndexByte(s[i+1:], '`'); closeIdx >= 0 {
			return i + 1 + closeIdx + 1, true
		}
	case '[':
		if allowLinks {
			if _, _, next, ok := parseInlineLink(s, i); ok {
				return next, true
			}
		}
	}
	return 0, false
}

func findDelimitedSpan(s string, start int, delim string, allowLinks bool) (inner string, next int, ok bool) {
	contentStart := start + len(delim)
	if contentStart >= len(s) {
		return "", 0, false
	}
	for i := contentStart; i < len(s); {
		if nextIdx, skipped := skipInlineProtectedSpan(s, i, allowLinks); skipped {
			i = nextIdx
			continue
		}
		if strings.HasPrefix(s[i:], delim) {
			if i > contentStart {
				inner = s[contentStart:i]
				if strings.TrimSpace(inner) != "" {
					return inner, i + len(delim), true
				}
			}
			return "", 0, false
		}
		i++
	}
	return "", 0, false
}

func findSingleStarSpan(s string, start int, allowLinks bool) (inner string, next int, ok bool) {
	contentStart := start + 1
	if contentStart >= len(s) || s[contentStart] == ' ' || s[contentStart] == '\t' {
		return "", 0, false
	}
	for i := contentStart; i < len(s); {
		if nextIdx, skipped := skipInlineProtectedSpan(s, i, allowLinks); skipped {
			i = nextIdx
			continue
		}
		if s[i] != '*' {
			i++
			continue
		}
		if i+1 < len(s) && s[i+1] == '*' {
			i += 2
			continue
		}
		if i == contentStart || s[i-1] == ' ' || s[i-1] == '\t' {
			i++
			continue
		}
		return s[contentStart:i], i + 1, true
	}
	return "", 0, false
}

func visibleHTMLRuneCount(s string) int {
	count := 0
	for i := 0; i < len(s); {
		switch s[i] {
		case '<':
			if end := strings.IndexByte(s[i+1:], '>'); end >= 0 {
				i += end + 2
				continue
			}
			i++
			count++
		case '&':
			if semi := strings.IndexByte(s[i+1:], ';'); semi > 0 && semi <= 8 {
				entity := s[i+1 : i+1+semi]
				if entity == "amp" || entity == "lt" || entity == "gt" || entity == "quot" {
					i += semi + 2
					count++
					continue
				}
			}
			i++
			count++
		default:
			_, size := utf8.DecodeRuneInString(s[i:])
			i += size
			count++
		}
	}
	return count
}
