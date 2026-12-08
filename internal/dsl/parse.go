// Package dsl implements pure, zero-I/O parsing for rachibot's DSL commands and HTML extraction.
package dsl

import (
	"regexp"
	"strings"

	"github.com/xqm32/rachibot/internal/model"
)

var (
	slashPrefixRe = regexp.MustCompile(`(?s)^/([^\s#<>]*)\s*(.*)$`)
	hashTagRe     = regexp.MustCompile(`(?s)^#([^\s<>]*)\s*(.*)$`)
	gtContextRe   = regexp.MustCompile(`(?s)^>\s*(.+)$`)
	ltContextRe   = regexp.MustCompile(`(?s)^<\s*(\d+)\s*>\s*(.*)$`)
	urlRe         = regexp.MustCompile("https?://[^\\s`]+")
)

// OrderedSet preserves insertion order of unique strings, matching JS Set semantics.
type OrderedSet struct {
	order []string
	items map[string]struct{}
}

// NewOrderedSet creates an empty OrderedSet.
func NewOrderedSet() *OrderedSet {
	return &OrderedSet{
		items: make(map[string]struct{}),
	}
}

// Add inserts v if not already present.
func (s *OrderedSet) Add(v string) {
	if _, ok := s.items[v]; ok {
		return
	}
	s.items[v] = struct{}{}
	s.order = append(s.order, v)
}

// Delete removes v from the set.
func (s *OrderedSet) Delete(v string) {
	if _, ok := s.items[v]; !ok {
		return
	}
	delete(s.items, v)
	for i, item := range s.order {
		if item == v {
			s.order = append(s.order[:i], s.order[i+1:]...)
			break
		}
	}
}

// Has reports whether v is in the set.
func (s *OrderedSet) Has(v string) bool {
	_, ok := s.items[v]
	return ok
}

// Values returns items in insertion order.
func (s *OrderedSet) Values() []string {
	out := make([]string, len(s.order))
	copy(out, s.order)
	return out
}

// LabelEntry preserves key insertion order for formatted label output.
type LabelEntry struct {
	Key    string
	Values []string // nil when tag had no ":value"
}

// Invocation is the parsed representation of an incoming request ("Parse, don't validate").
type Invocation struct {
	QQ         string
	Group      string
	RawMsg     string
	Msg        string
	Ref        string
	Image      string
	Name       string
	Chain      []string
	Tags       *OrderedSet
	Labels     map[string][]string
	LabelOrder []string
	Escaped    bool
}

// Parse parses req into a typed Invocation.
func Parse(req model.Request) (Invocation, error) {
	inv := Invocation{
		QQ:     req.QQ,
		Group:  req.Group,
		RawMsg: req.Msg,
		Msg:    req.Msg,
		Ref:    req.Ref,
		Image:  req.Image,
		Tags:   NewOrderedSet(),
		Labels: make(map[string][]string),
	}

	if strings.HasPrefix(inv.Msg, "/") {
		m := slashPrefixRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return Invocation{}, model.ErrBadInput("invalid / command")
		}
		inv.Name = m[1]
		inv.Msg = m[2]
	}
	inv.Chain = []string{inv.Name}

	for strings.HasPrefix(inv.Msg, "#") {
		m := hashTagRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return Invocation{}, model.ErrBadInput("invalid # command")
		}
		inv.Msg = m[2]
		for _, tag := range strings.Split(m[1], "#") {
			if k, v, ok := strings.Cut(tag, ":"); ok {
				inv.Tags.Add(k)
				if _, exists := inv.Labels[k]; !exists {
					inv.LabelOrder = append(inv.LabelOrder, k)
				}
				inv.Labels[k] = append(inv.Labels[k], v)
			} else {
				inv.Tags.Add(tag)
				if _, exists := inv.Labels[tag]; !exists {
					inv.LabelOrder = append(inv.LabelOrder, tag)
				}
				inv.Labels[tag] = nil
			}
		}
	}

	inv.Escaped = inv.Tags.Has("")
	if !inv.Escaped {
		if strings.HasPrefix(inv.Msg, ">") {
			m := gtContextRe.FindStringSubmatch(inv.Msg)
			if m == nil {
				inv.Msg = "context"
			} else {
				inv.Msg = m[1]
			}
			inv.Tags.Add("context")
		} else if strings.HasPrefix(inv.Msg, "<") {
			m := ltContextRe.FindStringSubmatch(inv.Msg)
			if m == nil {
				return Invocation{}, model.ErrBadInput("invalid <> command")
			}
			length := m[1]
			inv.Msg = m[2]
			inv.Tags.Add("context")
			if _, exists := inv.Labels["context"]; !exists {
				inv.LabelOrder = append(inv.LabelOrder, "context")
			}
			inv.Labels["context"] = []string{length}
		}
	}

	return inv, nil
}

// OrderedLabels returns all recorded labels in insertion order.
func (inv *Invocation) OrderedLabels() []LabelEntry {
	out := make([]LabelEntry, 0, len(inv.LabelOrder))
	for _, k := range inv.LabelOrder {
		out = append(out, LabelEntry{Key: k, Values: inv.Labels[k]})
	}
	return out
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
