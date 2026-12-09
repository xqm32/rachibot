// Package dsl implements pure, zero-I/O parsing for rachibot's DSL commands and HTML extraction.
//
// # Formal Header Grammar (LL(1) / Total Single-Pass)
//
// An incoming message M is split at the first Unicode whitespace rune:
//
//	Message     := Header (WS+ Body)? | PlainText
//	Header      := "/" Route? Tags? Context?
//	             | "#" Tags? Context?
//	             | ">"
//	             | "<" Digits ">"
//	Route       := [^\s#<>]*
//	Tags        := ("#" Segment)*
//	Segment     := Key (":" Value)?
//	Key         := [^\s#:<>]*
//	Value       := [^\s#<>]*
//	Context     := ">" | "<" Digits ">"
//	Digits      := [0-9]+
//	Body        := .*    (verbatim after trimming leading whitespace; never re-parsed)
//
// # Invariants
//
//  1. Body isolation: anything after the first whitespace rune is preserved verbatim in Msg.
//  2. Tag/label separation: "#k:v" adds a parameter value without setting HasBare(k).
//  3. Total termination: parsing is O(n) in len(Msg) with zero regex backtracking.
package dsl
