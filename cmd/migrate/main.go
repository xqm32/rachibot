// Package main runs the idempotent V1 -> V2 Redis schema migration utility.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
)

func main() {
	telemetry.InitLogger(os.Getenv("LOG_LEVEL"))
	dryRun := flag.Bool("dry-run", false, "inspect keys without writing to Redis")
	cleanup := flag.Bool("cleanup", false, "delete verified legacy V1 keys after migration")
	timeout := flag.Duration("timeout", 2*time.Minute, "migration timeout")
	flag.Parse()

	if err := run(*dryRun, *cleanup, *timeout); err != nil {
		slog.Error("migrate failed", "err", err)
		os.Exit(1)
	}
}

func run(dryRun, cleanup bool, timeout time.Duration) error {
	if dryRun && cleanup {
		return errors.New("--dry-run and --cleanup cannot be combined")
	}
	if timeout <= 0 {
		return errors.New("--timeout must be positive")
	}

	cfg := config.Load()
	kv, err := store.NewRedisStore(cfg.RedisURL)
	if err != nil {
		return err
	}
	defer func() { _ = kv.Close() }()

	sigCtx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	ctx, cancel := context.WithTimeout(sigCtx, timeout)
	defer cancel()

	var report store.MigrateReport
	if dryRun {
		report, err = store.DryRunMigrateV1ToV2(ctx, kv, store.MigrateOptions{
			DryRun: true,
		})
	} else {
		report, err = store.MigrateV1ToV2(ctx, kv, store.MigrateOptions{
			Cleanup: cleanup,
		})
	}
	if err != nil {
		return err
	}
	fmt.Println(report.Format())
	return nil
}
