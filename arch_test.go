package rachibot_test

import (
	"go/ast"
	"go/parser"
	"go/token"
	"io/fs"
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
			name:      "domain core must not depend on internal packages",
			forbidden: []string{moduleInternalPrefix},
		},
		"internal/config": {
			name:      "config must remain leaf dependency",
			forbidden: []string{moduleInternalPrefix},
		},
		"internal/dsl": {
			name:      "dsl must remain pure and zero-I/O",
			forbidden: []string{"net/http"},
		},
		"internal/bg": {
			name:      "bg must not depend on internal packages",
			forbidden: []string{moduleInternalPrefix},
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
			name: "http server must not depend on config, memos, command, pipeline, or provider",
			forbidden: []string{
				moduleInternalPrefix + "config",
				moduleInternalPrefix + "memos",
				moduleInternalPrefix + "command",
				moduleInternalPrefix + "pipeline",
				moduleInternalPrefix + "provider",
			},
		},
	}

	fset := token.NewFileSet()
	err := filepath.WalkDir("internal", func(path string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() || !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return nil
		}

		dir := filepath.ToSlash(filepath.Dir(path))
		r, ok := rules[dir]
		if !ok {
			return nil
		}

		f, err := parser.ParseFile(fset, path, nil, parser.ImportsOnly)
		if err != nil {
			t.Fatalf("parse %s: %v", path, err)
		}

		for _, imp := range f.Imports {
			impPath := strings.Trim(imp.Path.Value, `"`)
			if dir == "internal/dsl" && strings.HasPrefix(impPath, moduleInternalPrefix) && impPath != moduleInternalPrefix+"model" {
				t.Errorf("%s imports %q: %s", path, impPath, r.name)
				continue
			}
			for _, forbid := range r.forbidden {
				if hasForbiddenImport(impPath, forbid) {
					t.Errorf("%s imports forbidden %q: %s", path, impPath, r.name)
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

type sealedSumType struct {
	pkgPath  string
	iface    string
	marker   string
	variants map[string]struct{}
}

// TestSealedSumTypeExhaustiveness enforces ML/Rust-style exhaustiveness for every
// sealed Sum Type interface in internal/* (interfaces declaring an unexported
// zero-arg marker method `is<Interface>()`).
func TestSealedSumTypeExhaustiveness(t *testing.T) {
	type parsedFile struct {
		path    string
		pkgPath string
		file    *ast.File
	}

	fset := token.NewFileSet()
	var files []parsedFile
	err := filepath.WalkDir("internal", func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() || !strings.HasSuffix(p, ".go") || strings.HasSuffix(p, "_test.go") {
			return nil
		}
		f, err := parser.ParseFile(fset, p, nil, 0)
		if err != nil {
			t.Fatalf("parse %s: %v", p, err)
		}
		pkgPath := moduleInternalPrefix + strings.TrimPrefix(filepath.ToSlash(filepath.Dir(p)), "internal/")
		files = append(files, parsedFile{path: filepath.ToSlash(p), pkgPath: pkgPath, file: f})
		return nil
	})
	if err != nil {
		t.Fatalf("walk internal: %v", err)
	}

	// Pass 1: discover sealed interfaces per package.
	sumsByPkg := make(map[string][]*sealedSumType)
	for _, pf := range files {
		for _, decl := range pf.file.Decls {
			gd, ok := decl.(*ast.GenDecl)
			if !ok || gd.Tok != token.TYPE {
				continue
			}
			for _, spec := range gd.Specs {
				ts, ok := spec.(*ast.TypeSpec)
				if !ok {
					continue
				}
				it, ok := ts.Type.(*ast.InterfaceType)
				if !ok || it.Methods == nil {
					continue
				}
				for _, m := range it.Methods.List {
					if len(m.Names) != 1 {
						continue
					}
					mname := m.Names[0].Name
					if !strings.HasPrefix(mname, "is") || !strings.EqualFold(mname[2:], ts.Name.Name) {
						continue
					}
					ft, ok := m.Type.(*ast.FuncType)
					if !ok || (ft.Params != nil && len(ft.Params.List) > 0) || (ft.Results != nil && len(ft.Results.List) > 0) {
						continue
					}
					sumsByPkg[pf.pkgPath] = append(sumsByPkg[pf.pkgPath], &sealedSumType{
						pkgPath:  pf.pkgPath,
						iface:    ts.Name.Name,
						marker:   mname,
						variants: make(map[string]struct{}),
					})
				}
			}
		}
	}

	// Pass 2: collect all concrete variants implementing each sealed marker method.
	for _, pf := range files {
		sums := sumsByPkg[pf.pkgPath]
		if len(sums) == 0 {
			continue
		}
		for _, decl := range pf.file.Decls {
			fd, ok := decl.(*ast.FuncDecl)
			if !ok || fd.Recv == nil || len(fd.Recv.List) != 1 {
				continue
			}
			recvName := extractTypeName(fd.Recv.List[0].Type)
			if recvName == "" {
				continue
			}
			for _, st := range sums {
				if fd.Name.Name == st.marker {
					if _, isPtr := fd.Recv.List[0].Type.(*ast.StarExpr); isPtr {
						pos := fset.Position(fd.Pos())
						t.Errorf("%s:%d sealed variant %s uses pointer receiver for %s(); use value receiver for type-switch soundness",
							pos.Filename, pos.Line, recvName, st.marker)
					}
					st.variants[recvName] = struct{}{}
				}
			}
		}
	}

	// Pass 3: verify every TypeSwitchStmt that matches a sealed Sum Type covers all variants.
	checkedSwitches := 0
	for _, pf := range files {
		imports := make(map[string]string)
		for _, imp := range pf.file.Imports {
			impPath := strings.Trim(imp.Path.Value, `"`)
			if !strings.HasPrefix(impPath, moduleInternalPrefix) {
				continue
			}
			alias := path.Base(impPath)
			if imp.Name != nil && imp.Name.Name != "." && imp.Name.Name != "_" {
				alias = imp.Name.Name
			}
			imports[alias] = impPath
		}

		ast.Inspect(pf.file, func(n ast.Node) bool {
			tsw, ok := n.(*ast.TypeSwitchStmt)
			if !ok || tsw.Body == nil {
				return true
			}
			type qualifiedName struct {
				pkg  string
				name string
			}
			matched := make(map[qualifiedName]struct{})
			for _, stmt := range tsw.Body.List {
				cc, ok := stmt.(*ast.CaseClause)
				if !ok {
					continue
				}
				for _, expr := range cc.List {
					switch e := expr.(type) {
					case *ast.Ident:
						matched[qualifiedName{pkg: pf.pkgPath, name: e.Name}] = struct{}{}
					case *ast.StarExpr:
						if id, ok := e.X.(*ast.Ident); ok {
							matched[qualifiedName{pkg: pf.pkgPath, name: id.Name}] = struct{}{}
						} else if sel, ok := e.X.(*ast.SelectorExpr); ok {
							if pkgIdent, ok := sel.X.(*ast.Ident); ok {
								if targetPkg, found := imports[pkgIdent.Name]; found {
									matched[qualifiedName{pkg: targetPkg, name: sel.Sel.Name}] = struct{}{}
								}
							}
						}
					case *ast.SelectorExpr:
						if pkgIdent, ok := e.X.(*ast.Ident); ok {
							if targetPkg, found := imports[pkgIdent.Name]; found {
								matched[qualifiedName{pkg: targetPkg, name: e.Sel.Name}] = struct{}{}
							}
						}
					}
				}
			}

			for qn := range matched {
				for _, st := range sumsByPkg[qn.pkg] {
					if _, isVariant := st.variants[qn.name]; !isVariant {
						continue
					}
					checkedSwitches++
					var missing []string
					for variant := range st.variants {
						if _, covered := matched[qualifiedName{pkg: st.pkgPath, name: variant}]; !covered {
							missing = append(missing, variant)
						}
					}
					if len(missing) > 0 {
						slices.Sort(missing)
						pos := fset.Position(tsw.Pos())
						t.Errorf("%s:%d non-exhaustive type switch on %s.%s: missing %v",
							pos.Filename, pos.Line, path.Base(st.pkgPath), st.iface, missing)
					}
				}
			}
			return true
		})
	}

	if checkedSwitches == 0 {
		t.Fatal("expected TestSealedSumTypeExhaustiveness to verify at least one sealed type switch")
	}
}

func extractTypeName(expr ast.Expr) string {
	switch t := expr.(type) {
	case *ast.Ident:
		return t.Name
	case *ast.StarExpr:
		if id, ok := t.X.(*ast.Ident); ok {
			return id.Name
		}
	}
	return ""
}
