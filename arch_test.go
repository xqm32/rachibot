package rachibot_test

import (
	"encoding/json"
	"go/ast"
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
	"strings"
	"testing"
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
		"internal/cards": {
			name: "cards adapter must not depend on config, store, memos, command, pipeline, server, telegram, or provider",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "provider",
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
		"internal/command": {
			name: "command layer must not depend on config, memos, pipeline, transport, or provider",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "provider",
			},
		},
		"internal/pipeline": {
			name: "pipeline must not depend on concrete provider adapters, config, memos, or transport",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "server",
				moduleInternalPrefix + "telegram",
				moduleInternalPrefix + "provider/",
			},
		},
		"internal/telegram": {
			name: "telegram adapter must not depend on config, store, memos, command, pipeline, or server",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "server",
			},
		},
		"internal/server": {
			name: "http server must not depend on config, store, memos, command, pipeline, or provider",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "store",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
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
			for _, forbid := range r.forbidden {
				if hasForbiddenImport(impPath, forbid) {
					t.Errorf("%s imports forbidden %q: %s", p, impPath, r.name)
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
	type listedPkg struct {
		ImportPath string   `json:"ImportPath"`
		Dir        string   `json:"Dir"`
		Export     string   `json:"Export"`
		GoFiles    []string `json:"GoFiles"`
	}

	out, err := exec.CommandContext(t.Context(), "go", "list", "-export", "-deps", "-json", "./internal/...").Output()
	if err != nil {
		t.Fatalf("go list -export -deps ./internal/...: %v", err)
	}

	exportFiles := make(map[string]string)
	var internalPkgs []listedPkg
	dec := json.NewDecoder(strings.NewReader(string(out)))
	for dec.More() {
		var lp listedPkg
		if err := dec.Decode(&lp); err != nil {
			t.Fatalf("decode go list output: %v", err)
		}
		if lp.Export != "" {
			exportFiles[lp.ImportPath] = lp.Export
		}
		if strings.HasPrefix(lp.ImportPath, moduleInternalPrefix) && len(lp.GoFiles) > 0 {
			internalPkgs = append(internalPkgs, lp)
		}
	}
	if len(internalPkgs) == 0 {
		t.Fatal("go list returned zero internal packages")
	}

	fset := token.NewFileSet()
	gcImporter := importer.ForCompiler(fset, "gc", func(importPath string) (io.ReadCloser, error) {
		expPath, ok := exportFiles[importPath]
		if !ok || expPath == "" {
			return nil, fs.ErrNotExist
		}
		return os.Open(expPath)
	})

	type checkedPkg struct {
		pkgPath string
		files   []*ast.File
		info    *types.Info
	}

	sealedByKey := make(map[typeKey]*sealedSumType)
	var checked []checkedPkg

	for _, lp := range internalPkgs {
		astFiles := make([]*ast.File, 0, len(lp.GoFiles))
		for _, gf := range lp.GoFiles {
			full := filepath.Join(lp.Dir, gf)
			f, err := parser.ParseFile(fset, full, nil, 0)
			if err != nil {
				t.Fatalf("parse %s: %v", full, err)
			}
			astFiles = append(astFiles, f)
		}

		info := &types.Info{
			Types: make(map[ast.Expr]types.TypeAndValue),
		}
		conf := types.Config{Importer: gcImporter}
		tPkg, err := conf.Check(lp.ImportPath, fset, astFiles, info)
		if err != nil {
			t.Fatalf("type-check %s: %v", lp.ImportPath, err)
		}
		checked = append(checked, checkedPkg{
			pkgPath: lp.ImportPath,
			files:   astFiles,
			info:    info,
		})

		// Pass 1: discover sealed interfaces declared in tPkg.
		scope := tPkg.Scope()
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
					key:      typeKey{pkg: lp.ImportPath, name: tn.Name()},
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
					st.variants[typeKey{pkg: lp.ImportPath, name: tn.Name()}] = struct{}{}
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
	for _, cp := range checked {
		for _, file := range cp.files {
			ast.Inspect(file, func(n ast.Node) bool {
				tsw, ok := n.(*ast.TypeSwitchStmt)
				if !ok || tsw.Body == nil {
					return true
				}
				switched := extractTypeSwitchExpr(tsw)
				if switched == nil {
					return true
				}
				tv, ok := cp.info.Types[switched]
				if !ok || tv.Type == nil {
					return true
				}
				swKey, ok := canonicalNamedKey(tv.Type)
				if !ok {
					return true
				}
				st, isSealed := sealedByKey[swKey]
				if !isSealed {
					return true
				}

				checkedSwitches++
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
						t.Errorf("%s:%d forbidden default branch in exhaustive type switch on %s.%s (handle all variants explicitly; use `case nil:` if nil is expected)",
							pos.Filename, pos.Line, path.Base(st.key.pkg), st.key.name)
						continue
					}
					for _, caseExpr := range cc.List {
						if id, ok := caseExpr.(*ast.Ident); ok && id.Name == "nil" {
							continue
						}
						ctv, ok := cp.info.Types[caseExpr]
						if !ok || ctv.Type == nil {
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
						t.Errorf("%s:%d non-exhaustive type switch on %s.%s: missing %v",
							pos.Filename, pos.Line, path.Base(st.key.pkg), st.key.name, missing)
					}
				}
				return true
			})
		}
	}

	if checkedSwitches == 0 {
		t.Fatal("expected TestSealedSumTypeExhaustiveness to verify at least one sealed type switch")
	}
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
	if ptr, ok := t.(*types.Pointer); ok {
		t = types.Unalias(ptr.Elem())
	}
	named, ok := t.(*types.Named)
	if !ok || named.Obj() == nil || named.Obj().Pkg() == nil {
		return typeKey{}, false
	}
	return typeKey{
		pkg:  named.Obj().Pkg().Path(),
		name: named.Obj().Name(),
	}, true
}
