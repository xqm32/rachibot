package rachibot_test

import (
	"context"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/constant"
	"go/importer"
	"go/parser"
	"go/token"
	"go/types"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"unicode"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/pipeline"
	"github.com/xqm32/rachibot/internal/telegram"
)

const moduleInternalPrefix = "github.com/xqm32/rachibot/internal/"

func TestArchitecturalBoundaries(t *testing.T) {
	type rule struct {
		name      string
		forbidden []string
	}

	rules := map[string]rule{
		"internal/model": {
			name:      "domain core must remain dependency- and regex-free",
			forbidden: []string{moduleInternalPrefix, "regexp"},
		},
		"internal/config": {
			name:      "config must remain leaf dependency",
			forbidden: []string{moduleInternalPrefix},
		},
		"internal/dsl": {
			name:      "dsl must remain pure, zero-I/O, and zero-regex",
			forbidden: []string{"net/http", "regexp"},
		},
		"internal/bg": {
			name:      "bg must not depend on internal packages",
			forbidden: []string{moduleInternalPrefix},
		},
		"internal/netguard": {
			name:      "netguard must remain pure stdlib SSRF leaf package",
			forbidden: []string{moduleInternalPrefix, "regexp"},
		},
		"internal/i18n": {
			name:      "i18n must remain pure stdlib leaf package",
			forbidden: []string{moduleInternalPrefix, "regexp"},
		},
		"internal/ui": {
			name:      "ui must remain pure proportional presentation module (stdlib + i18n only)",
			forbidden: []string{"net/http", "regexp"},
		},
		"internal/cards": {
			name: "cards adapter must only depend on model, netguard, and telemetry within internal/",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "i18n",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
				"regexp",
			},
		},
		"internal/provider": {
			name: "provider port must not depend on outer adapters or application layers",
			forbidden: []string{
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "config",
			},
		},
		"internal/provider/gemini": {
			name: "provider adapter must not depend on outer layers or sibling provider adapters",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider/opencode",
				moduleInternalPrefix + "provider/openrouter",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
			},
		},
		"internal/provider/opencode": {
			name: "provider adapter must not depend on outer layers or sibling provider adapters",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider/gemini",
				moduleInternalPrefix + "provider/openrouter",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
			},
		},
		"internal/provider/openrouter": {
			name: "provider adapter must not depend on outer layers or sibling provider adapters",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider/gemini",
				moduleInternalPrefix + "provider/opencode",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
			},
		},
		"internal/store": {
			name: "store must not depend on application, pipeline, command, or transport layers",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
			},
		},
		"internal/memos": {
			name: "memos must only depend on model and telemetry within internal/",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "i18n",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "ui",
			},
		},
		"internal/telemetry": {
			name:      "telemetry must only depend on model within internal/",
			forbidden: []string{moduleInternalPrefix},
		},
		"internal/command": {
			name: "command layer must not depend on app, cards, config, memos, pipeline, transport, or provider",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "provider",
				"regexp",
			},
		},
		"internal/pipeline": {
			name: "pipeline must not depend on concrete provider adapters, app, cards, config, memos, netguard, or transport",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "netguard",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "provider/",
				"regexp",
			},
		},
		"internal/telegram": {
			name: "telegram adapter must not depend on app, cards, config, store, memos, command, dsl, netguard, pipeline, provider, server, or ui",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "netguard",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "ui",
				"regexp",
			},
		},
		"internal/server": {
			name: "http server must not depend on app, cards, config, store, memos, command, dsl, i18n, netguard, pipeline, provider, or ui",
			forbidden: []string{
				moduleInternalPrefix + "app",
				moduleInternalPrefix + "cards",
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "i18n",
				moduleInternalPrefix + "netguard",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
				moduleInternalPrefix + "ui",
				"regexp",
			},
		},
		"internal/app": {
			name: "composition root must not bypass domain/parser/ui/netguard cores or use regex",
			forbidden: []string{
				moduleInternalPrefix + "bg",
				moduleInternalPrefix + "dsl",
				moduleInternalPrefix + "i18n",
				moduleInternalPrefix + "netguard",
				moduleInternalPrefix + "ui",
				"regexp",
			},
		},
	}

	fset := token.NewFileSet()
	err := filepath.WalkDir("internal", func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() || !strings.HasSuffix(p, ".go") || strings.HasSuffix(p, "_test.go") {
			return nil
		}

		dir := filepath.ToSlash(filepath.Dir(p))
		r, ok := rules[dir]
		if !ok {
			return nil
		}

		f, err := parser.ParseFile(fset, p, nil, parser.ImportsOnly)
		if err != nil {
			t.Fatalf("parse %s: %v", p, err)
		}

		for _, imp := range f.Imports {
			impPath := strings.Trim(imp.Path.Value, `"`)
			if dir == "internal/dsl" && strings.HasPrefix(impPath, moduleInternalPrefix) && impPath != moduleInternalPrefix+"model" {
				t.Errorf("%s imports %q: %s", p, impPath, r.name)
				continue
			}
			if dir == "internal/config" && impPath == moduleInternalPrefix+"netguard" {
				continue
			}
			if dir == "internal/ui" && strings.HasPrefix(impPath, moduleInternalPrefix) && impPath != moduleInternalPrefix+"i18n" {
				t.Errorf("%s imports %q: %s", p, impPath, r.name)
				continue
			}
			if dir == "internal/telemetry" && impPath == moduleInternalPrefix+"model" {
				continue
			}
			for _, forbid := range r.forbidden {
				if hasForbiddenImport(impPath, forbid) {
					t.Errorf("%s imports forbidden %q: %s", p, impPath, r.name)
				}
			}
		}

		// Verify documented pure-core files remain free of net/http and regexp.
		switch filepath.ToSlash(p) {
		case "internal/command/calc.go",
			"internal/command/dev.go",
			"internal/command/geek.go",
			"internal/command/lol.go",
			"internal/command/market.go",
			"internal/command/ops.go",
			"internal/command/todo.go",
			"internal/command/todo_ai.go",
			"internal/command/util.go",
			"internal/pipeline/plan.go",
			"internal/telegram/format.go",
			"internal/telegram/html.go",
			"internal/telegram/parse.go":
			for _, imp := range f.Imports {
				impPath := strings.Trim(imp.Path.Value, `"`)
				if impPath == "net/http" || impPath == "regexp" {
					t.Errorf("%s imports forbidden %q: pure core must remain net/http- and regex-free", p, impPath)
				}
			}
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk internal: %v", err)
	}
}

func hasForbiddenImport(impPath, forbid string) bool {
	if strings.HasSuffix(forbid, "/") {
		return strings.HasPrefix(impPath, forbid)
	}
	if forbid == moduleInternalPrefix {
		return strings.HasPrefix(impPath, moduleInternalPrefix)
	}
	return impPath == forbid || strings.HasPrefix(impPath, forbid+"/")
}

type typeKey struct {
	pkg  string
	name string
}

type checkedInternalPkg struct {
	pkgPath string
	tPkg    *types.Package
	files   []*ast.File
	info    *types.Info
}

type internalGraph struct {
	fset *token.FileSet
	pkgs []checkedInternalPkg
}

var (
	internalGraphOnce sync.Once
	cachedGraph       *internalGraph
	cachedGraphErr    error
)

func mustLoadInternalGraph(t *testing.T) *internalGraph {
	t.Helper()
	ctx := t.Context()
	internalGraphOnce.Do(func() {
		cachedGraph, cachedGraphErr = buildInternalGraph(ctx)
	})
	if cachedGraphErr != nil {
		t.Fatal(cachedGraphErr)
	}
	return cachedGraph
}

func buildInternalGraph(ctx context.Context) (*internalGraph, error) {
	type listedPkg struct {
		ImportPath string   `json:"ImportPath"`
		Dir        string   `json:"Dir"`
		Export     string   `json:"Export"`
		GoFiles    []string `json:"GoFiles"`
	}

	out, err := exec.CommandContext(ctx, "go", "list", "-export", "-deps", "-json", "./internal/...").Output()
	if err != nil {
		return nil, err
	}

	exportFiles := make(map[string]string)
	var internalPkgs []listedPkg
	dec := json.NewDecoder(strings.NewReader(string(out)))
	for dec.More() {
		var lp listedPkg
		if err := dec.Decode(&lp); err != nil {
			return nil, err
		}
		if lp.Export != "" {
			exportFiles[lp.ImportPath] = lp.Export
		}
		if strings.HasPrefix(lp.ImportPath, moduleInternalPrefix) && len(lp.GoFiles) > 0 {
			internalPkgs = append(internalPkgs, lp)
		}
	}
	if len(internalPkgs) == 0 {
		return nil, os.ErrNotExist
	}

	fset := token.NewFileSet()
	gcImporter := importer.ForCompiler(fset, "gc", func(importPath string) (io.ReadCloser, error) {
		expPath, ok := exportFiles[importPath]
		if !ok || expPath == "" {
			return nil, fs.ErrNotExist
		}
		return os.Open(expPath)
	})

	pkgs := make([]checkedInternalPkg, 0, len(internalPkgs))
	for _, lp := range internalPkgs {
		astFiles := make([]*ast.File, 0, len(lp.GoFiles))
		for _, gf := range lp.GoFiles {
			full := filepath.Join(lp.Dir, gf)
			f, err := parser.ParseFile(fset, full, nil, 0)
			if err != nil {
				return nil, err
			}
			astFiles = append(astFiles, f)
		}

		info := &types.Info{
			Types: make(map[ast.Expr]types.TypeAndValue),
			Uses:  make(map[*ast.Ident]types.Object),
		}
		conf := types.Config{Importer: gcImporter}
		tPkg, err := conf.Check(lp.ImportPath, fset, astFiles, info)
		if err != nil {
			return nil, err
		}
		pkgs = append(pkgs, checkedInternalPkg{
			pkgPath: lp.ImportPath,
			tPkg:    tPkg,
			files:   astFiles,
			info:    info,
		})
	}
	return &internalGraph{fset: fset, pkgs: pkgs}, nil
}

type sealedSumType struct {
	key      typeKey
	iface    *types.Interface
	marker   string
	variants map[typeKey]struct{}
}

// TestSealedSumTypeExhaustiveness uses full go/types semantic analysis across internal/*
// to enforce ML/Rust-style exhaustiveness for every sealed Sum Type interface (interfaces
// declaring an unexported zero-arg marker method `is<Interface>()`):
//   - Every concrete variant must implement the marker via value receiver.
//   - Every TypeSwitchStmt over a sealed sum type must cover ALL concrete variants.
//   - Catch-all `default:` branches on sealed sum-type switches are forbidden (explicit `case nil:` is allowed).
func TestSealedSumTypeExhaustiveness(t *testing.T) {
	graph := mustLoadInternalGraph(t)
	fset := graph.fset

	sealedByKey := make(map[typeKey]*sealedSumType)
	for _, cp := range graph.pkgs {
		// Pass 1: discover sealed interfaces declared in cp.tPkg.
		scope := cp.tPkg.Scope()
		var pkgSums []*sealedSumType
		for _, name := range scope.Names() {
			tn, ok := scope.Lookup(name).(*types.TypeName)
			if !ok || tn.IsAlias() {
				continue
			}
			iface, ok := tn.Type().Underlying().(*types.Interface)
			if !ok {
				continue
			}
			for m := range iface.ExplicitMethods() {
				if m.Exported() {
					continue
				}
				mname := m.Name()
				if !strings.HasPrefix(mname, "is") || !strings.EqualFold(mname[2:], tn.Name()) {
					continue
				}
				sig, ok := m.Type().(*types.Signature)
				if !ok || sig.Params().Len() != 0 || sig.Results().Len() != 0 {
					continue
				}
				st := &sealedSumType{
					key:      typeKey{pkg: cp.pkgPath, name: tn.Name()},
					iface:    iface,
					marker:   mname,
					variants: make(map[typeKey]struct{}),
				}
				sealedByKey[st.key] = st
				pkgSums = append(pkgSums, st)
			}
		}

		// Pass 2: collect all concrete variants implementing each sealed interface via value receiver.
		if len(pkgSums) == 0 {
			continue
		}
		for _, name := range scope.Names() {
			tn, ok := scope.Lookup(name).(*types.TypeName)
			if !ok || tn.IsAlias() {
				continue
			}
			if _, isIface := tn.Type().Underlying().(*types.Interface); isIface {
				continue
			}
			ptrType := types.NewPointer(tn.Type())
			for _, st := range pkgSums {
				switch {
				case types.Implements(tn.Type(), st.iface):
					st.variants[typeKey{pkg: cp.pkgPath, name: tn.Name()}] = struct{}{}
				case types.Implements(ptrType, st.iface):
					pos := fset.Position(tn.Pos())
					t.Errorf("%s:%d sealed variant %s uses pointer receiver for %s(); use value receiver for type-switch soundness",
						pos.Filename, pos.Line, tn.Name(), st.marker)
				}
			}
		}
	}

	// Pass 3: semantically verify every TypeSwitchStmt whose switched expression has a sealed Sum Type.
	checkedSwitches := 0
	for _, cp := range graph.pkgs {
		for _, file := range cp.files {
			ast.Inspect(file, func(n ast.Node) bool {
				tsw, ok := n.(*ast.TypeSwitchStmt)
				if !ok || tsw.Body == nil {
					return true
				}
				if checkSealedTypeSwitch(fset, cp.info, tsw, sealedByKey, func(msg string) {
					t.Error(msg)
				}) {
					checkedSwitches++
				}
				return true
			})
		}
	}

	if checkedSwitches == 0 {
		t.Fatal("expected TestSealedSumTypeExhaustiveness to verify at least one sealed type switch")
	}
}

func checkSealedTypeSwitch(
	fset *token.FileSet,
	info *types.Info,
	tsw *ast.TypeSwitchStmt,
	sealedByKey map[typeKey]*sealedSumType,
	reportErr func(string),
) bool {
	switched := extractTypeSwitchExpr(tsw)
	if switched == nil {
		return false
	}
	tv, ok := info.Types[switched]
	if !ok || tv.Type == nil {
		return false
	}
	swKey, ok := canonicalNamedKey(tv.Type)
	if !ok {
		return false
	}
	st, isSealed := sealedByKey[swKey]
	if !isSealed {
		return false
	}

	covered := make(map[typeKey]struct{}, len(st.variants))
	hasDefault := false
	for _, stmt := range tsw.Body.List {
		cc, ok := stmt.(*ast.CaseClause)
		if !ok {
			continue
		}
		if len(cc.List) == 0 {
			hasDefault = true
			pos := fset.Position(cc.Pos())
			reportErr(fmt.Sprintf("%s:%d forbidden default branch in exhaustive type switch on %s.%s (handle all variants explicitly; use `case nil:` if nil is expected)",
				pos.Filename, pos.Line, path.Base(st.key.pkg), st.key.name))
			continue
		}
		for _, caseExpr := range cc.List {
			if id, ok := caseExpr.(*ast.Ident); ok && id.Name == "nil" {
				continue
			}
			ctv, ok := info.Types[caseExpr]
			if !ok || ctv.Type == nil {
				continue
			}
			if ptr, isPtr := types.Unalias(ctv.Type).(*types.Pointer); isPtr {
				if elemKey, ok := canonicalNamedKey(ptr.Elem()); ok {
					if _, isVariant := st.variants[elemKey]; isVariant {
						pos := fset.Position(caseExpr.Pos())
						reportErr(fmt.Sprintf("%s:%d forbidden pointer case *%s.%s in type switch on value-receiver sealed sum type %s.%s",
							pos.Filename, pos.Line, path.Base(elemKey.pkg), elemKey.name, path.Base(st.key.pkg), st.key.name))
					}
				}
				continue
			}
			if vk, ok := canonicalNamedKey(ctv.Type); ok {
				covered[vk] = struct{}{}
			}
		}
	}

	if !hasDefault || len(covered) > 0 {
		var missing []string
		for variantKey := range st.variants {
			if _, ok := covered[variantKey]; !ok {
				missing = append(missing, variantKey.name)
			}
		}
		if len(missing) > 0 {
			slices.Sort(missing)
			pos := fset.Position(tsw.Pos())
			reportErr(fmt.Sprintf("%s:%d non-exhaustive type switch on %s.%s: missing %v",
				pos.Filename, pos.Line, path.Base(st.key.pkg), st.key.name, missing))
		}
	}
	return true
}

func extractTypeSwitchExpr(tsw *ast.TypeSwitchStmt) ast.Expr {
	switch s := tsw.Assign.(type) {
	case *ast.AssignStmt:
		if len(s.Rhs) == 1 {
			if ta, ok := s.Rhs[0].(*ast.TypeAssertExpr); ok {
				return ta.X
			}
		}
	case *ast.ExprStmt:
		if ta, ok := s.X.(*ast.TypeAssertExpr); ok {
			return ta.X
		}
	}
	return nil
}

func canonicalNamedKey(t types.Type) (typeKey, bool) {
	if t == nil {
		return typeKey{}, false
	}
	t = types.Unalias(t)
	named, ok := t.(*types.Named)
	if !ok || named.Obj() == nil || named.Obj().Pkg() == nil {
		return typeKey{}, false
	}
	return typeKey{
		pkg:  named.Obj().Pkg().Path(),
		name: named.Obj().Name(),
	}, true
}

func TestSealedSumTypeRejectsPointerCase(t *testing.T) {
	const src = `package p
type sum interface{ isSum() }
type a struct{}
func (a) isSum() {}
type b struct{}
func (b) isSum() {}
func f(s sum) {
	switch s.(type) {
	case *a:
	case b:
	}
}
`
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, "p.go", src, 0)
	if err != nil {
		t.Fatal(err)
	}
	info := &types.Info{
		Types: make(map[ast.Expr]types.TypeAndValue),
		Uses:  make(map[*ast.Ident]types.Object),
	}
	conf := types.Config{}
	tPkg, err := conf.Check("example.com/p", fset, []*ast.File{f}, info)
	if err != nil {
		t.Fatal(err)
	}
	st := &sealedSumType{
		key:    typeKey{pkg: tPkg.Path(), name: "sum"},
		marker: "isSum",
		variants: map[typeKey]struct{}{
			{pkg: tPkg.Path(), name: "a"}: {},
			{pkg: tPkg.Path(), name: "b"}: {},
		},
	}
	sealedByKey := map[typeKey]*sealedSumType{st.key: st}
	var errs []string
	ast.Inspect(f, func(n ast.Node) bool {
		if tsw, ok := n.(*ast.TypeSwitchStmt); ok {
			checkSealedTypeSwitch(fset, info, tsw, sealedByKey, func(msg string) {
				errs = append(errs, msg)
			})
		}
		return true
	})
	joined := strings.Join(errs, "\n")
	if !strings.Contains(joined, "forbidden pointer case *p.a") || !strings.Contains(joined, "missing [a]") {
		t.Fatalf("expected pointer-case and missing-variant errors, got:\n%s", joined)
	}
}

func TestI18nInvariants(t *testing.T) {
	graph := mustLoadInternalGraph(t)
	fset := graph.fset

	i18nPkgPath := moduleInternalPrefix + "i18n"
	modelPkgPath := moduleInternalPrefix + "model"
	dslPkgPath := moduleInternalPrefix + "dsl"

	domainErrorFuncs := map[string]int{
		"ErrBadInput":            0,
		"ErrMissing":             0,
		"ErrDenied":              0,
		"ErrUnprocessableEntity": 0,
		"ErrServiceUnavailable":  0,
		"ErrTooManyRequests":     0,
		"WrapDomainError":        1,
	}

	checkedI18nCalls := 0
	for _, cp := range graph.pkgs {
		info := cp.info
		for _, f := range cp.files {
			ast.Inspect(f, func(n ast.Node) bool {
				call, ok := n.(*ast.CallExpr)
				if !ok {
					return true
				}
				fn := calledFuncObj(info, call.Fun)
				if fn == nil || fn.Pkg() == nil {
					return true
				}
				pkgPath := fn.Pkg().Path()
				name := fn.Name()
				pos := fset.Position(call.Pos())

				if pkgPath == i18nPkgPath {
					switch name {
					case "Pick", "ByLocale":
						if len(call.Args) >= 3 {
							checkedI18nCalls++
							if zh, ok := constString(info, call.Args[1]); ok && strings.TrimSpace(zh) == "" {
								t.Errorf("%s:%d empty zh string in i18n.%s", pos.Filename, pos.Line, name)
							}
							if en, ok := constString(info, call.Args[2]); ok {
								if strings.TrimSpace(en) == "" {
									t.Errorf("%s:%d empty en string in i18n.%s", pos.Filename, pos.Line, name)
								}
								if containsHanRune(en) {
									t.Errorf("%s:%d en string in i18n.%s contains Han rune: %q", pos.Filename, pos.Line, name, en)
								}
							}
						}
					case "PickF", "ByLocaleF":
						if len(call.Args) >= 3 {
							checkedI18nCalls++
							zhFmt, okZh := constString(info, call.Args[1])
							enFmt, okEn := constString(info, call.Args[2])
							if okEn && containsHanRune(enFmt) {
								t.Errorf("%s:%d enFmt in i18n.%s contains Han rune: %q", pos.Filename, pos.Line, name, enFmt)
							}
							if okZh && okEn {
								if strings.TrimSpace(zhFmt) == "" || strings.TrimSpace(enFmt) == "" {
									t.Errorf("%s:%d empty format string in i18n.%s", pos.Filename, pos.Line, name)
									return true
								}
								zhSlots, zhMax, zhErr := parsePrintfSlots(zhFmt)
								enSlots, enMax, enErr := parsePrintfSlots(enFmt)
								if zhErr != nil {
									t.Errorf("%s:%d invalid zh printf format in i18n.%s: %v", pos.Filename, pos.Line, name, zhErr)
									return true
								}
								if enErr != nil {
									t.Errorf("%s:%d invalid en printf format in i18n.%s: %v", pos.Filename, pos.Line, name, enErr)
									return true
								}
								if !mapsEqualSlots(zhSlots, enSlots) {
									t.Errorf("%s:%d printf verb mismatch in i18n.%s: zh=%v en=%v", pos.Filename, pos.Line, name, zhSlots, enSlots)
								}
								if !call.Ellipsis.IsValid() {
									passedArgs := len(call.Args) - 3
									if zhMax != passedArgs || enMax != passedArgs {
										t.Errorf("%s:%d printf arg count mismatch in i18n.%s: passed=%d zh_needs=%d en_needs=%d",
											pos.Filename, pos.Line, name, passedArgs, zhMax, enMax)
									}
								}
							}
						}
					}
					return true
				}

				// Also check fmt.Sprintf(i18n.ByLocale/Pick(...), args...) and fmt.Fprintf(w, i18n.ByLocale/Pick(...), args...).
				if pkgPath == "fmt" && (name == "Sprintf" || name == "Fprintf") {
					fmtIdx := 0
					if name == "Fprintf" {
						fmtIdx = 1
					}
					if len(call.Args) > fmtIdx {
						if fmtCall, ok := call.Args[fmtIdx].(*ast.CallExpr); ok {
							innerFn := calledFuncObj(info, fmtCall.Fun)
							if innerFn != nil && innerFn.Pkg() != nil && innerFn.Pkg().Path() == i18nPkgPath &&
								(innerFn.Name() == "Pick" || innerFn.Name() == "ByLocale") && len(fmtCall.Args) >= 3 {
								zhFmt, okZh := constString(info, fmtCall.Args[1])
								enFmt, okEn := constString(info, fmtCall.Args[2])
								if okZh && okEn {
									checkedI18nCalls++
									zhSlots, zhMax, zhErr := parsePrintfSlots(zhFmt)
									enSlots, enMax, enErr := parsePrintfSlots(enFmt)
									switch {
									case zhErr != nil:
										t.Errorf("%s:%d invalid zh printf format in fmt.%s(i18n.%s): %v", pos.Filename, pos.Line, name, innerFn.Name(), zhErr)
									case enErr != nil:
										t.Errorf("%s:%d invalid en printf format in fmt.%s(i18n.%s): %v", pos.Filename, pos.Line, name, innerFn.Name(), enErr)
									default:
										if !mapsEqualSlots(zhSlots, enSlots) {
											t.Errorf("%s:%d printf verb mismatch in fmt.%s(i18n.%s): zh=%v en=%v", pos.Filename, pos.Line, name, innerFn.Name(), zhSlots, enSlots)
										}
										if !call.Ellipsis.IsValid() {
											passedArgs := len(call.Args) - (fmtIdx + 1)
											if zhMax != passedArgs || enMax != passedArgs {
												t.Errorf("%s:%d printf arg count mismatch in fmt.%s(i18n.%s): passed=%d zh_needs=%d en_needs=%d",
													pos.Filename, pos.Line, name, innerFn.Name(), passedArgs, zhMax, enMax)
											}
										}
									}
								}
							}
						}
					}
					return true
				}

				// Exclude dsl.ParseError fallback Error() and domain tests; require all production domain errors to be localized.
				if pkgPath == modelPkgPath && cp.pkgPath != dslPkgPath {
					if msgIdx, isErrCtor := domainErrorFuncs[name]; isErrCtor && len(call.Args) > msgIdx {
						if msg, ok := constString(info, call.Args[msgIdx]); ok && containsHanRune(msg) {
							t.Errorf("%s:%d unlocalized Han rune in model.%s(%q) (route via i18n)", pos.Filename, pos.Line, name, msg)
						}
					}
				}
				return true
			})
		}
	}

	if checkedI18nCalls == 0 {
		t.Fatal("expected TestI18nInvariants to inspect at least one i18n call")
	}
}

// TestInternalSafetyInvariants verifies across all non-test internal/* packages that
// unbounded default HTTP helpers/clients and process-terminating exits are never used.
func TestInternalSafetyInvariants(t *testing.T) {
	graph := mustLoadInternalGraph(t)
	fset := graph.fset

	for _, cp := range graph.pkgs {
		for ident, obj := range cp.info.Uses {
			if obj == nil || obj.Pkg() == nil {
				continue
			}
			pkgPath := obj.Pkg().Path()
			name := obj.Name()
			pos := fset.Position(ident.Pos())

			switch pkgPath {
			case "net/http":
				switch name {
				case "DefaultClient":
					if _, isVar := obj.(*types.Var); isVar {
						t.Errorf("%s:%d forbidden http.DefaultClient in internal package (use a bounded http.Client)", pos.Filename, pos.Line)
					}
				case "Get", "Post", "PostForm", "Head":
					if isPackageLevelFunc(obj) {
						t.Errorf("%s:%d forbidden http.%s in internal package (use an explicit bounded http.Client)", pos.Filename, pos.Line, name)
					}
				}
			case "os":
				if name == "Exit" && isPackageLevelFunc(obj) {
					t.Errorf("%s:%d forbidden os.Exit in internal package (return error to cmd/)", pos.Filename, pos.Line)
				}
			case "log":
				switch name {
				case "Fatal", "Fatalf", "Fatalln":
					if isPackageLevelFunc(obj) {
						t.Errorf("%s:%d forbidden log.%s in internal package (return error to cmd/)", pos.Filename, pos.Line, name)
					}
				}
			}
		}
	}
}

func isPackageLevelFunc(obj types.Object) bool {
	fn, ok := obj.(*types.Func)
	if !ok {
		return false
	}
	sig, ok := fn.Type().(*types.Signature)
	return ok && sig.Recv() == nil
}

func calledFuncObj(info *types.Info, fun ast.Expr) *types.Func {
	switch e := fun.(type) {
	case *ast.Ident:
		fn, _ := info.Uses[e].(*types.Func)
		return fn
	case *ast.SelectorExpr:
		fn, _ := info.Uses[e.Sel].(*types.Func)
		return fn
	}
	return nil
}

func constString(info *types.Info, expr ast.Expr) (string, bool) {
	tv, ok := info.Types[expr]
	if !ok || tv.Value == nil || tv.Value.Kind() != constant.String {
		return "", false
	}
	return constant.StringVal(tv.Value), true
}

func containsHanRune(s string) bool {
	for _, r := range s {
		if unicode.Is(unicode.Han, r) {
			return true
		}
	}
	return false
}

func parsePrintfSlots(format string) (slots map[int]string, maxSlot int, err error) {
	slots = make(map[int]string)
	nextArg := 1
	for i := 0; i < len(format); i++ {
		if format[i] != '%' {
			continue
		}
		if i+1 < len(format) && format[i+1] == '%' {
			i++
			continue
		}
		j := i + 1
		// Skip flags
		for j < len(format) && strings.ContainsRune("+-# 0", rune(format[j])) {
			j++
		}
		// Optional explicit argument index [N]
		explicitSlot := 0
		if nextSlot, nextIdx, ok := parseArgIndex(format, j); ok {
			explicitSlot = nextSlot
			j = nextIdx
		}
		// Width (* or digits)
		if j < len(format) && format[j] == '*' {
			wSlot := nextArg
			nextArg++
			slots[wSlot] = "width:*"
			if wSlot > maxSlot {
				maxSlot = wSlot
			}
			j++
		} else {
			for j < len(format) && format[j] >= '0' && format[j] <= '9' {
				j++
			}
		}
		// Precision
		if j < len(format) && format[j] == '.' {
			j++
			if pSlot, pIdx, ok := parseArgIndex(format, j); ok {
				j = pIdx
				if j < len(format) && format[j] == '*' {
					slots[pSlot] = "prec:*"
					if pSlot > maxSlot {
						maxSlot = pSlot
					}
					nextArg = pSlot + 1
					j++
				}
			} else if j < len(format) && format[j] == '*' {
				pSlot := nextArg
				nextArg++
				slots[pSlot] = "prec:*"
				if pSlot > maxSlot {
					maxSlot = pSlot
				}
				j++
			} else {
				for j < len(format) && format[j] >= '0' && format[j] <= '9' {
					j++
				}
			}
		}
		if explicitSlot == 0 {
			if nextSlot, nextIdx, ok := parseArgIndex(format, j); ok {
				explicitSlot = nextSlot
				j = nextIdx
			}
		}
		if j >= len(format) {
			return nil, 0, fs.ErrInvalid
		}
		verb := string(format[j])
		slot := explicitSlot
		if slot == 0 {
			slot = nextArg
			nextArg++
		} else {
			nextArg = slot + 1
		}
		if prev, exists := slots[slot]; exists && prev != verb {
			// Same arg used twice with different verbs: preserve canonical join
			slots[slot] = prev + "," + verb
		} else {
			slots[slot] = verb
		}
		if slot > maxSlot {
			maxSlot = slot
		}
		i = j
	}
	return slots, maxSlot, nil
}

func parseArgIndex(s string, idx int) (slot int, next int, ok bool) {
	if idx >= len(s) || s[idx] != '[' {
		return 0, idx, false
	}
	end := strings.IndexByte(s[idx:], ']')
	if end <= 1 {
		return 0, idx, false
	}
	n, err := strconv.Atoi(s[idx+1 : idx+end])
	if err != nil || n <= 0 {
		return 0, idx, false
	}
	return n, idx + end + 1, true
}

func mapsEqualSlots(a, b map[int]string) bool {
	if len(a) != len(b) {
		return false
	}
	for k, va := range a {
		if vb, ok := b[k]; !ok || va != vb {
			return false
		}
	}
	return true
}

func isASCIICompactCommand(s string) bool {
	if s == "" {
		return false
	}
	for i := range len(s) {
		c := s[i]
		if (c < 'a' || c > 'z') && (c < '0' || c > '9') {
			return false
		}
	}
	return true
}

func TestTelegramCompactCommandsSync(t *testing.T) {
	seen := make(map[string]struct{})
	for _, trig := range command.Triggers() {
		if isASCIICompactCommand(trig) {
			seen[trig] = struct{}{}
		}
	}
	for _, trig := range pipeline.BuiltinCommandNames() {
		if isASCIICompactCommand(trig) {
			seen[trig] = struct{}{}
		}
	}

	want := make([]string, 0, len(seen))
	for k := range seen {
		want = append(want, k)
	}
	slices.Sort(want)

	got := telegram.CompactCommands()
	if slices.Equal(want, got) {
		return
	}

	wantSet := make(map[string]struct{}, len(want))
	for _, k := range want {
		wantSet[k] = struct{}{}
	}
	gotSet := make(map[string]struct{}, len(got))
	for _, k := range got {
		gotSet[k] = struct{}{}
	}

	var missing, extra []string
	for _, k := range want {
		if _, ok := gotSet[k]; !ok {
			missing = append(missing, k)
		}
	}
	for _, k := range got {
		if _, ok := wantSet[k]; !ok {
			extra = append(extra, k)
		}
	}
	t.Fatalf("telegram.CompactCommands() out of sync with command/pipeline triggers:\n  missing in telegram: %v\n  extra in telegram:   %v", missing, extra)
}
