package dsl

import (
	"regexp"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/xqm32/rachibot/internal/model"
)

var urlRe = regexp.MustCompile("https?://[^\\s`]+")

// TagEntry represents a single parsed tag or key:value label in insertion order.
type TagEntry struct {
	Key     string
	Values  []string // non-empty when "#key:value" appeared
	HasBare bool     // true when bare "#key" appeared
}

// TagSet preserves insertion order of unique tag keys and their optional values.
type TagSet struct {
	order   []string
	entries map[string]*TagEntry
}

// NewTagSet creates an empty TagSet.
func NewTagSet() *TagSet {
	return &TagSet{
		entries: make(map[string]*TagEntry),
	}
}

func (t *TagSet) ensureEntry(key string) *TagEntry {
	if e, ok := t.entries[key]; ok {
		return e
	}
	e := &TagEntry{Key: key}
	t.entries[key] = e
	t.order = append(t.order, key)
	return e
}

// AddBare records a bare "#key" tag without clearing any existing label values for key.
func (t *TagSet) AddBare(key string) {
	t.ensureEntry(key).HasBare = true
}

// AddLabel records a "#key:value" parameter while preserving any existing values or bare flag.
func (t *TagSet) AddLabel(key, value string) {
	e := t.ensureEntry(key)
	e.Values = append(e.Values, value)
}

// Merge returns a new TagSet forming the associative monoid product of t and other.
// Neither receiver nor argument is mutated; a nil or empty TagSet acts as the identity element.
func (t *TagSet) Merge(other *TagSet) *TagSet {
	out := NewTagSet()
	appendAll := func(src *TagSet) {
		if src == nil {
			return
		}
		for _, k := range src.order {
			srcEntry := src.entries[k]
			dstEntry := out.ensureEntry(k)
			dstEntry.HasBare = dstEntry.HasBare || srcEntry.HasBare
			dstEntry.Values = append(dstEntry.Values, srcEntry.Values...)
		}
	}
	appendAll(t)
	appendAll(other)
	return out
}

// Without returns a new TagSet containing all entries from t except those named in keys.
func (t *TagSet) Without(keys ...string) *TagSet {
	out := NewTagSet()
	if t == nil {
		return out
	}
	omit := make(map[string]struct{}, len(keys))
	for _, k := range keys {
		omit[k] = struct{}{}
	}
	for _, k := range t.order {
		if _, skip := omit[k]; skip {
			continue
		}
		srcEntry := t.entries[k]
		out.order = append(out.order, k)
		out.entries[k] = &TagEntry{
			Key:     srcEntry.Key,
			Values:  slices.Clone(srcEntry.Values),
			HasBare: srcEntry.HasBare,
		}
	}
	return out
}

// Has reports whether key is present either as a bare tag or as a labeled parameter.
func (t *TagSet) Has(key string) bool {
	if t == nil {
		return false
	}
	_, ok := t.entries[key]
	return ok
}

// HasBare reports whether key appeared as a bare "#key" tag.
func (t *TagSet) HasBare(key string) bool {
	if t == nil {
		return false
	}
	e, ok := t.entries[key]
	return ok && e.HasBare
}

// Values returns a copy of all values attached to key via "#key:value".
func (t *TagSet) Values(key string) []string {
	if t == nil {
		return nil
	}
	e, ok := t.entries[key]
	if !ok || len(e.Values) == 0 {
		return nil
	}
	return slices.Clone(e.Values)
}

// First returns the first value attached to key via "#key:value".
func (t *TagSet) First(key string) (string, bool) {
	if t == nil {
		return "", false
	}
	e, ok := t.entries[key]
	if !ok || len(e.Values) == 0 {
		return "", false
	}
	return e.Values[0], true
}

// Keys returns all tag keys in insertion order.
func (t *TagSet) Keys() []string {
	if t == nil {
		return []string{}
	}
	out := make([]string, len(t.order))
	copy(out, t.order)
	return out
}

// BareKeys returns keys that appeared as bare "#key" tags in insertion order.
func (t *TagSet) BareKeys() []string {
	if t == nil {
		return nil
	}
	out := make([]string, 0, len(t.order))
	for _, k := range t.order {
		if t.entries[k].HasBare {
			out = append(out, k)
		}
	}
	return out
}

// Entries returns all tag entries in insertion order.
func (t *TagSet) Entries() []TagEntry {
	if t == nil {
		return nil
	}
	out := make([]TagEntry, 0, len(t.order))
	for _, k := range t.order {
		e := t.entries[k]
		out = append(out, TagEntry{
			Key:     e.Key,
			Values:  slices.Clone(e.Values),
			HasBare: e.HasBare,
		})
	}
	return out
}

// Invocation is the parsed representation of an incoming request ("Parse, don't validate").
type Invocation struct {
	QQ            string
	Group         string
	RawMsg        string
	Msg           string
	Ref           string
	Image         string
	ImageData     []byte
	ImageMIME     string
	Name          string
	Chain         []string
	Tags          *TagSet
	Context       bool
	ContextLength *int
	Escaped       bool
}

// Parse parses req into a typed Invocation.
//
// Everything before the first whitespace rune is treated as a single DSL header
// (when starting with '/', '#', '>', or '<...>') of the form:
//
//	[/<route>][#<tag>[:<val>]...][> | <N>]
//
// Everything after the first whitespace rune (with leading whitespace trimmed)
// is preserved verbatim as Msg.
func Parse(req model.Request) (Invocation, error) {
	inv := Invocation{
		QQ:        req.QQ,
		Group:     req.Group,
		RawMsg:    req.Msg,
		Msg:       req.Msg,
		Ref:       req.Ref,
		Image:     req.Image,
		ImageData: req.ImageData,
		ImageMIME: req.ImageMIME,
		Chain:     []string{""},
		Tags:      NewTagSet(),
	}
	if req.Msg == "" {
		return inv, nil
	}

	head, tail := splitHeader(req.Msg)
	if !isHeaderToken(head) {
		return inv, nil
	}

	if strings.HasSuffix(head, ">") {
		if ltIdx := strings.LastIndexByte(head, '<'); ltIdx >= 0 {
			numStr := head[ltIdx+1 : len(head)-1]
			n, ok := parseNonNegDigits(numStr)
			if !ok {
				return Invocation{}, model.ErrBadInput("invalid <> command")
			}
			inv.Context = true
			inv.ContextLength = &n
			head = head[:ltIdx]
		} else {
			inv.Context = true
			head = head[:len(head)-1]
			if tail == "" {
				tail = "context"
			}
		}
	}

	if strings.ContainsAny(head, "<>") {
		return Invocation{}, model.ErrBadInput("invalid <> command")
	}

	if head != "" {
		hashIdx := strings.IndexByte(head, '#')
		if strings.HasPrefix(head, "/") {
			if hashIdx >= 0 {
				inv.Name = head[1:hashIdx]
			} else {
				inv.Name = head[1:]
			}
		}
		if hashIdx >= 0 {
			for seg := range strings.SplitSeq(head[hashIdx+1:], "#") {
				if k, v, ok := strings.Cut(seg, ":"); ok {
					inv.Tags.AddLabel(k, v)
				} else {
					inv.Tags.AddBare(seg)
				}
			}
		}
	}

	inv.Escaped = inv.Tags.HasBare("")
	inv.Chain = []string{inv.Name}
	inv.Msg = tail
	return inv, nil
}

// FormatHeader renders the canonical whitespace-free DSL header for inv.
// Returns "" when inv carries no route, tags, or context directive.
func FormatHeader(inv Invocation) string {
	var b strings.Builder
	if inv.Name != "" {
		b.WriteByte('/')
		b.WriteString(inv.Name)
	}
	for _, entry := range inv.Tags.Entries() {
		for _, val := range entry.Values {
			b.WriteByte('#')
			b.WriteString(entry.Key)
			b.WriteByte(':')
			b.WriteString(val)
		}
		if entry.HasBare || len(entry.Values) == 0 {
			b.WriteByte('#')
			b.WriteString(entry.Key)
		}
	}
	if inv.Context {
		if inv.ContextLength != nil {
			b.WriteByte('<')
			b.WriteString(strconv.Itoa(*inv.ContextLength))
			b.WriteByte('>')
		} else {
			b.WriteByte('>')
		}
	}
	return b.String()
}

func splitHeader(s string) (head, tail string) {
	idx := strings.IndexFunc(s, unicode.IsSpace)
	if idx < 0 {
		return s, ""
	}
	return s[:idx], strings.TrimLeftFunc(s[idx:], unicode.IsSpace)
}

func isHeaderToken(head string) bool {
	if head == "" {
		return false
	}
	switch head[0] {
	case '/', '#':
		return true
	case '>':
		return head == ">"
	case '<':
		return len(head) >= 2 && strings.HasSuffix(head, ">")
	default:
		return false
	}
}

func parseNonNegDigits(s string) (int, bool) {
	if s == "" {
		return 0, false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, false
		}
	}
	n, err := strconv.Atoi(s)
	if err != nil {
		return 0, false
	}
	return n, true
}

// ExtractURLs extracts deduplicated http/https URLs from ref followed by msg.
func ExtractURLs(ref, msg string) []string {
	seen := make(map[string]struct{})
	var urls []string
	for _, src := range []string{ref, msg} {
		if src == "" {
			continue
		}
		for _, u := range urlRe.FindAllString(src, -1) {
			if _, ok := seen[u]; ok {
				continue
			}
			seen[u] = struct{}{}
			urls = append(urls, u)
		}
	}
	return urls
}
