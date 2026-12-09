package rachibot_test

import (
	"go/parser"
	"go/token"
	"io/fs"
	"path/filepath"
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
