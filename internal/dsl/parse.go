package dsl

import (
	"net/url"
	"slices"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/model"
)

// TagEntry represents a single parsed tag or key:value label in insertion order.
type TagEntry struct {
	Key     string
	Values  []string // non-empty when "#key:value" appeared
	HasBare bool     // true when bare "#key" appeared
}

// TagSet is an immutable ordered collection of unique tag keys and their optional values.
type TagSet struct {
	order   []string
	entries map[string]*TagEntry
}

// emptyTagSet is a shared read-only TagSet used on tagless Parse invocations.
// Never return it from NewTagSet(), which backs mutable builders.
var emptyTagSet = &TagSet{}

// NewTagSet returns an empty TagSet with an initialized map for builders.
func NewTagSet() *TagSet {
	return &TagSet{
		entries: make(map[string]*TagEntry),
	}
}

// TagSetFromBare constructs an immutable TagSet containing the given bare tag keys.
func TagSetFromBare(keys ...string) *TagSet {
	b := NewTagSetBuilder()
	for _, k := range keys {
		b.AddBare(k)
	}
	return b.Build()
}

// TagSetBuilder constructs an immutable TagSet during parsing or merging.
type TagSetBuilder struct {
	set *TagSet
}

// NewTagSetBuilder initializes a builder for constructing a frozen TagSet.
func NewTagSetBuilder() *TagSetBuilder {
	return &TagSetBuilder{set: NewTagSet()}
}

func (b *TagSetBuilder) ensureEntry(key string) *TagEntry {
	if e, ok := b.set.entries[key]; ok {
		return e
	}
	e := &TagEntry{Key: key}
	b.set.entries[key] = e
	b.set.order = append(b.set.order, key)
	return e
}

// AddBare records a bare "#key" tag without clearing any existing label values for key.
func (b *TagSetBuilder) AddBare(key string) *TagSetBuilder {
	b.ensureEntry(key).HasBare = true
	return b
}

// AddLabel records a "#key:value" parameter while preserving any existing values or bare flag.
func (b *TagSetBuilder) AddLabel(key, value string) *TagSetBuilder {
	e := b.ensureEntry(key)
	e.Values = append(e.Values, value)
	return b
}

// Build freezes and returns the constructed immutable TagSet.
func (b *TagSetBuilder) Build() *TagSet {
	out := b.set
	b.set = NewTagSet()
	return out
}

// Merge returns a new TagSet forming the associative monoid product of t and other.
// Neither receiver nor argument is mutated; a nil or empty TagSet acts as the identity element.
func (t *TagSet) Merge(other *TagSet) *TagSet {
	b := NewTagSetBuilder()
	appendAll := func(src *TagSet) {
		if src == nil {
			return
		}
		for _, k := range src.order {
			srcEntry := src.entries[k]
			dstEntry := b.ensureEntry(k)
			dstEntry.HasBare = dstEntry.HasBare || srcEntry.HasBare
			dstEntry.Values = append(dstEntry.Values, srcEntry.Values...)
		}
	}
	appendAll(t)
	appendAll(other)
	return b.Build()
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

type contextMode uint8

const (
	contextOff contextMode = iota
	contextDefault
	contextFixed
)

// ContextDirective is a zero-allocation value ADT representing the tail context
// modifier of a DSL header: disabled, default length (">"), or fixed length ("<N>").
type ContextDirective struct {
	mode   contextMode
	length int
}

// MaxContextLength defines the upper bound for persisted conversation turns [0, 42].
const MaxContextLength = 42

// ContextDefault constructs an enabled ContextDirective with default length semantics (">").
func ContextDefault() ContextDirective {
	return ContextDirective{mode: contextDefault}
}

// ContextWithLength constructs an enabled ContextDirective clamped to [0, MaxContextLength] ("<N>").
func ContextWithLength(n int) ContextDirective {
	if n < 0 {
		n = 0
	} else if n > MaxContextLength {
		n = MaxContextLength
	}
	return ContextDirective{mode: contextFixed, length: n}
}

// Enabled reports whether the context directive was specified.
func (c ContextDirective) Enabled() bool {
	return c.mode != contextOff
}

// Length returns (n, true) when an explicit length ("<N>") was provided, or (0, false) otherwise.
func (c ContextDirective) Length() (int, bool) {
	if c.mode != contextFixed {
		return 0, false
	}
	return c.length, true
}

// Invocation is the parsed representation of an incoming request ("Parse, don't validate").
type Invocation struct {
	QQ         string
	Group      string
	RawMsg     string
	Msg        string
	Ref        string
	RefAuthor  string
	Image      string
	Attachment model.Part
	Name       string
	Chain      []string
	Tags       *TagSet
	Context    ContextDirective
	Escaped    bool
}

// ParseErrorCode classifies typed DSL syntax errors without embedding localized strings.
type ParseErrorCode uint8

// Typed DSL parse error codes.
const (
	ErrContextFormat ParseErrorCode = iota + 1
	ErrContextRange
)

// ParseError is a typed DSL parse failure implementing errors.Is(..., model.ErrInvalidInput).
type ParseError struct {
	Code ParseErrorCode
}

// Error returns the default Chinese diagnostic message for standalone callers and tests.
func (e *ParseError) Error() string {
	switch e.Code {
	case ErrContextFormat:
		return "上下文长度格式有误，请使用 <数字>（0~42）\n示例：/x/g<10> 总结一下"
	case ErrContextRange:
		return "上下文长度需在 0~42 之间\n示例：/x/g<10> 总结一下"
	default:
		return "命令格式有误"
	}
}

// Unwrap aligns ParseError with model.ErrInvalidInput at transport boundaries.
func (e *ParseError) Unwrap() error {
	return model.ErrInvalidInput
}

// Parse parses req into a typed Invocation.
func Parse(req model.Request) (Invocation, error) {
	inv := Invocation{
		QQ:         req.QQ,
		Group:      req.Group,
		RawMsg:     req.Msg,
		Msg:        req.Msg,
		Ref:        req.Ref,
		RefAuthor:  req.RefAuthor,
		Image:      req.Image,
		Attachment: parseAttachment(req.Image, req.ImageData, req.ImageMIME),
		Tags:       emptyTagSet,
	}
	if req.Msg == "" {
		inv.Chain = []string{""}
		return inv, nil
	}

	head, tail := splitHeader(req.Msg)
	if !isHeaderToken(head) {
		inv.Chain = []string{""}
		return inv, nil
	}

	if strings.HasSuffix(head, ">") {
		if ltIdx := strings.LastIndexByte(head, '<'); ltIdx >= 0 {
			numStr := head[ltIdx+1 : len(head)-1]
			n, ok := parseNonNegDigits(numStr)
			if !ok {
				return Invocation{}, &ParseError{Code: ErrContextFormat}
			}
			if n > MaxContextLength {
				return Invocation{}, &ParseError{Code: ErrContextRange}
			}
			inv.Context = ContextWithLength(n)
			head = head[:ltIdx]
		} else {
			inv.Context = ContextDefault()
			head = head[:len(head)-1]
		}
	}

	if strings.ContainsAny(head, "<>") {
		return Invocation{}, &ParseError{Code: ErrContextFormat}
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
			tb := NewTagSetBuilder()
			for seg := range strings.SplitSeq(head[hashIdx+1:], "#") {
				if k, v, ok := strings.Cut(seg, ":"); ok {
					tb.AddLabel(k, v)
				} else {
					tb.AddBare(seg)
				}
			}
			inv.Tags = tb.Build()
		}
	}

	inv.Escaped = inv.Tags.HasBare("")
	inv.Chain = []string{inv.Name}
	inv.Msg = tail
	return inv, nil
}

func parseAttachment(rawURL string, data []byte, mimeType string) model.Part {
	if len(data) > 0 {
		ct := model.NormalizeMIME(mimeType)
		if ct == "" {
			ct = "application/octet-stream"
		}
		return model.InlineFilePart{
			Data:      data,
			MediaType: ct,
		}
	}
	if img := strings.TrimSpace(rawURL); img != "" {
		if mediaType, ok := parseSupportedImageURL(img, mimeType); ok {
			return model.FilePart{
				MediaType: mediaType,
				URL:       img,
			}
		}
	}
	return nil
}

func parseSupportedImageURL(raw, hintMIME string) (string, bool) {
	if raw == "" {
		return "", false
	}
	if len(raw) >= 5 && strings.EqualFold(raw[:5], "data:") {
		meta, _, ok := strings.Cut(raw[len("data:"):], ",")
		if !ok {
			return "", false
		}
		rawMIME, _, _ := strings.Cut(meta, ";")
		mediaType := model.NormalizeMIME(rawMIME)
		if !strings.HasPrefix(mediaType, "image/") || len(mediaType) <= len("image/") {
			return "", false
		}
		return mediaType, true
	}
	u, err := url.Parse(raw)
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "" {
		return "", false
	}
	if hint := model.NormalizeMIME(hintMIME); strings.HasPrefix(hint, "image/") && len(hint) > len("image/") {
		return hint, true
	}
	return "image", true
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
	if n, hasLen := inv.Context.Length(); hasLen {
		b.WriteByte('<')
		b.WriteString(strconv.Itoa(n))
		b.WriteByte('>')
	} else if inv.Context.Enabled() {
		b.WriteByte('>')
	}
	return b.String()
}

// FormatInvocation renders inv back into canonical DSL text satisfying the retract
// invariant Parse(FormatInvocation(inv)) == inv for all parsed Invocations.
func FormatInvocation(inv Invocation) string {
	hdr := FormatHeader(inv)
	if hdr == "" {
		if inv.Msg == "" {
			return ""
		}
		first, _ := splitHeader(inv.Msg)
		if isHeaderToken(first) {
			return "/ " + inv.Msg
		}
		return inv.Msg
	}
	if inv.Msg == "" {
		return hdr
	}
	return hdr + " " + inv.Msg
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
		if len(head) < 3 || !strings.HasSuffix(head, ">") {
			return false
		}
		_, ok := parseNonNegDigits(head[1 : len(head)-1])
		return ok
	default:
		return false
	}
}

func parseNonNegDigits(s string) (int, bool) {
	if s == "" {
		return 0, false
	}
	n := 0
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, false
		}
		if n <= MaxContextLength {
			n = n*10 + int(s[i]-'0')
		}
	}
	return n, true
}

// ExtractURLs extracts deduplicated http/https URLs from ref followed by msg
// using a zero-regex linear scanner that balances parentheses and trims trailing sentence punctuation.
func ExtractURLs(ref, msg string) []string {
	seen := make(map[string]struct{})
	var urls []string
	for _, src := range []string{ref, msg} {
		if src == "" {
			continue
		}
		scanURLs(src, func(u string) {
			if _, ok := seen[u]; ok {
				return
			}
			seen[u] = struct{}{}
			urls = append(urls, u)
		})
	}
	return urls
}

func scanURLs(src string, emit func(string)) {
	for i := 0; i < len(src); {
		var schemeLen int
		switch {
		case strings.HasPrefix(src[i:], "https://"):
			schemeLen = len("https://")
		case strings.HasPrefix(src[i:], "http://"):
			schemeLen = len("http://")
		default:
			i++
			continue
		}
		end := i + schemeLen
		for end < len(src) {
			r, size := utf8.DecodeRuneInString(src[end:])
			if isURLStopRune(r) {
				break
			}
			end += size
		}
		candidate := trimTrailingURLPunct(src[i:end])
		if len(candidate) > schemeLen {
			emit(candidate)
		}
		i = end
	}
}

func isURLStopRune(r rune) bool {
	if unicode.IsSpace(r) {
		return true
	}
	switch r {
	case '`', '<', '>', '"', '，', '。', '；', '：', '！', '？', '、', '（', '）', '【', '】', '「', '」', '《', '》':
		return true
	default:
		return false
	}
}

func trimTrailingURLPunct(raw string) string {
	for len(raw) > 0 {
		r, size := utf8.DecodeLastRuneInString(raw)
		switch r {
		case '.', ',', ';', ':', '!', '?', '。', '，', '；', '！', '？', '、', '>', '"', '\'':
			raw = raw[:len(raw)-size]
		case ')':
			if strings.Count(raw, ")") > strings.Count(raw, "(") {
				raw = raw[:len(raw)-size]
			} else {
				return raw
			}
		case ']':
			if strings.Count(raw, "]") > strings.Count(raw, "[") {
				raw = raw[:len(raw)-size]
			} else {
				return raw
			}
		case '}':
			if strings.Count(raw, "}") > strings.Count(raw, "{") {
				raw = raw[:len(raw)-size]
			} else {
				return raw
			}
		default:
			return raw
		}
	}
	return raw
}
