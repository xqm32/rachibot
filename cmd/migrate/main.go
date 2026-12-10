// Package main runs the idempotent V1 -> V2 Redis schema migration utility.
package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"time"

	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/store"
)

func main() {
	dryRun := flag.Bool("dry-run", false, "inspect keys without writing to Redis")
	cleanup := flag.Bool("cleanup", false, "delete verified legacy V1 keys after migration")
	flag.Parse()

	if err := run(*dryRun, *cleanup); err != nil {
		fmt.Fprintf(os.Stderr, "migrate failed: %v\n", err)
		os.Exit(1)
	}
}

func run(dryRun, cleanup bool) error {
	cfg := config.Load()
	kv, err := store.NewRedisStore(cfg.RedisURL)
	if err != nil {
		return err
	}
	defer func() { _ = kv.Close() }()

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	report, err := store.MigrateV1ToV2(ctx, kv, store.MigrateOptions{
		DryRun:  dryRun,
		Cleanup: cleanup,
	})
	if err != nil {
		return err
	}
	fmt.Println(report.Format())
	return nil
}
