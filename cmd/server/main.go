// Package main runs the rachibot HTTP and webhook server.
package main

import (
	"context"
	"errors"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"
	_ "time/tzdata"

	"github.com/xqm32/rachibot/internal/app"
	"github.com/xqm32/rachibot/internal/telemetry"
)

func main() {
	telemetry.InitLogger(os.Getenv("LOG_LEVEL"))
	if err := run(); err != nil {
		slog.Error("server exited with error", "err", err)
		os.Exit(1)
	}
}

func run() error {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	application, err := app.NewServer(ctx)
	if err != nil {
		return err
	}
	defer application.Close()

	var menuWG sync.WaitGroup
	menuParentCtx, cancelMenu := context.WithCancel(ctx)
	defer menuWG.Wait()
	defer cancelMenu()
	if application.Cfg.BotToken != "" && application.Bot != nil {
		menuWG.Go(func() {
			menuCtx, menuCancel := context.WithTimeout(menuParentCtx, 5*time.Second)
			defer menuCancel()
			if menuErr := application.Bot.SetMyCommands(menuCtx); menuErr != nil && !errors.Is(menuErr, context.Canceled) {
				slog.Warn("telegram setMyCommands failed", "err", menuErr)
			}
		})
	}

	reqCtx, cancelReqs := context.WithCancel(context.Background())
	defer cancelReqs()

	httpServer := &http.Server{
		Addr:              ":" + application.Cfg.Port,
		Handler:           application.Server.Handler(),
		BaseContext:       func(net.Listener) context.Context { return reqCtx },
		ErrorLog:          slog.NewLogLogger(slog.Default().Handler(), slog.LevelError),
		ReadHeaderTimeout: 15 * time.Second,
		ReadTimeout:       30 * time.Second,
		WriteTimeout:      11 * time.Minute,
		IdleTimeout:       120 * time.Second,
		MaxHeaderBytes:    64 << 10,
	}

	errCh := make(chan error, 1)
	go func() {
		slog.Info("rachibot server listening", "addr", httpServer.Addr)
		if err := httpServer.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			errCh <- err
		}
		close(errCh)
	}()

	select {
	case err := <-errCh:
		if err != nil {
			return err
		}
	case <-ctx.Done():
	}

	slog.Info("shutting down rachibot server")
	shutdownCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := httpServer.Shutdown(shutdownCtx); err != nil {
		slog.Error("http shutdown failed", "err", err)
		cancelReqs()
		if closeErr := httpServer.Close(); closeErr != nil && !errors.Is(closeErr, http.ErrServerClosed) {
			slog.Error("http close failed", "err", closeErr)
		}
	} else {
		cancelReqs()
	}
	application.Drain(15 * time.Second)
	slog.Info("shutdown complete")
	return nil
}
