// Package main runs the rachibot Telegram long-polling worker.
package main

import (
	"context"
	"errors"
	"log/slog"
	"os"
	"os/signal"
	"syscall"
	"time"
	_ "time/tzdata"

	"github.com/xqm32/rachibot/internal/app"
	"github.com/xqm32/rachibot/internal/telemetry"
)

func main() {
	telemetry.InitLogger(os.Getenv("LOG_LEVEL"))
	if err := run(); err != nil {
		slog.Error("bot exited with error", "err", err)
		os.Exit(1)
	}
}

func run() error {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	application, err := app.New(ctx, "rachibot-bot")
	if err != nil {
		return err
	}
	defer application.Close()

	slog.Info("starting rachibot telegram polling")
	menuCtx, menuCancel := context.WithTimeout(ctx, 5*time.Second)
	if menuErr := application.Bot.SetMyCommands(menuCtx); menuErr != nil {
		slog.Warn("telegram setMyCommands failed", "err", menuErr)
	}
	menuCancel()
	if err := application.Bot.StartPolling(ctx); err != nil && !errors.Is(err, context.Canceled) {
		return err
	}
	application.Drain(20 * time.Second)
	slog.Info("bot shutdown complete")
	return nil
}
